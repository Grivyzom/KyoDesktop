//! Production-Ready AI Agent Chat System in Rust using Dioxus.
//!
//! Features:
//! - Idiomatic Signals (`use_signal`), async spawning with non-blocking tasks (`spawn`).
//! - Complete data model: `Role`, `MessageStatus`, `ToolCall`, `Message`.
//! - Streaming emulation with token-by-token emission and auto-scroll snapping via `document::eval`.
//! - Cancellation support via task handles (`Stop Generating`).
//! - Resilient error handling with retry capability and graceful UI fallbacks.
//! - Responsive Tailwind CSS dark-mode layout with sticky auto-expanding input bar.

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};
use serde::{Deserialize, Serialize};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use crate::message_actions::{before_draft, focus_end, use_clock, CopyButton, SentAt, UserMessage};
use crate::chats::{use_chats, ChatLink, OpenChat};
use crate::voice::{start_transcription, stop_transcription, AudioWaveBars, VoiceState};
use crate::music::{trigger_music_action, use_music_context};

// ============================================================================
// KYO AI PROTOCOL DATA MODELS (POST /api/v1/ai/ask/stream)
// ============================================================================

#[derive(Serialize, Debug)]
pub struct AskRequest {
    pub question: String,
    pub use_context: bool,
    pub history: Vec<HistoryMessage>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HistoryMessage {
    pub role: String, // "user" | "assistant"
    pub content: String,
}

/// event: delta -> { "text": "..." }
#[derive(Deserialize, Debug)]
pub struct DeltaPayload {
    pub text: String,
}

/// event: sources -> { "sources": [ { "title": "...", "score": 0.8 } ] }
#[derive(Deserialize, Debug)]
pub struct SourcesPayload {
    pub sources: Vec<SourceItem>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SourceItem {
    pub title: String,
    pub score: Option<f64>,
}

/// event: actions -> { "actions": [...] }
#[derive(Deserialize, Debug)]
pub struct ActionsPayload {
    pub actions: Vec<serde_json::Value>,
}

/// event: done -> { "answer": "...", "model": "...", "usage": {...} }
#[derive(Deserialize, Debug)]
pub struct DonePayload {
    pub answer: Option<String>,
    pub model: Option<String>,
}

/// event: error -> { "error": "..." }
#[derive(Deserialize, Debug)]
pub struct ErrorPayload {
    pub error: String,
}

// ============================================================================
// 1. DATA MODELS & STRONG TYPING
// ============================================================================

/// Represents the role of a message participant in the LLM conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Role {
    User,
    Assistant,
    System(String),
}

/// Lifecycle status of an individual message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum MessageStatus {
    Sending,
    Sent,
    Streaming,
    Error(String),
}

/// Agent tool or function invocation structure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    /// Identificador de la herramienta; `name` es lo que se muestra.
    pub tool: String,
    pub name: String,
    pub args: String,
    pub output: Option<String>,
    pub is_error: bool,
}

/// Represents a chat message within the conversation thread.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub role: Role,
    pub content: String,
    pub timestamp: u64,
    pub status: MessageStatus,
    pub tool_calls: Vec<ToolCall>,
    pub sources: Vec<kyo_harness::Source>,
}

impl Message {
    /// Creates a new message with a generated timestamp and ID.
    pub fn new(role: Role, content: impl Into<String>, status: MessageStatus) -> Self {
        Self {
            id: generate_unique_id(),
            role,
            content: content.into(),
            timestamp: current_timestamp_secs(),
            status,
            tool_calls: Vec::new(),
            sources: Vec::new(),
        }
    }

    /// Helper constructor for user messages.
    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content, MessageStatus::Sent)
    }

    /// Helper constructor for assistant streaming messages.
    pub fn assistant_streaming() -> Self {
        Self::new(Role::Assistant, "", MessageStatus::Streaming)
    }

    /// Helper constructor for system notifications/prompts.
    pub fn system(content: impl Into<String>) -> Self {
        Self::new(
            Role::System("System Guardrail".to_string()),
            content,
            MessageStatus::Sent,
        )
    }
}

/// Thread-safe generator for unique message IDs.
fn generate_unique_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let ts = current_timestamp_secs();
    format!("msg-{ts}-{id}")
}

/// Returns the current Unix timestamp in seconds.
pub(crate) fn current_timestamp_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Baja al final de la conversación. Sin `force`, solo si el usuario ya estaba cerca, para no
/// interrumpir su lectura.
fn scroll_to_end(force: bool) {
    let _ = document::eval(&format!(
        "requestAnimationFrame(() => {{ const e = document.getElementById('chat-scroll-container'); \
         if (e && ({force} || e.scrollHeight - e.scrollTop - e.clientHeight < 240)) e.scrollTop = e.scrollHeight; }});"
    ));
}

// ============================================================================
// 2. ROOT CONTAINER & CONTROLLER (ChatContainer)
// ============================================================================

const CHAT_CSS: &str = include_str!("../assets/styling/chat.css");

/// Conversación actual.
#[component]
pub fn ChatContainer() -> Element {
    let chat = use_chats().current();
    rsx! {
        // En una lista, porque solo ahí la clave hace que cada conversación tenga su propia vista.
        for chat in [chat] {
            ChatPane { key: "{chat.id}", chat }
        }
    }
}

/// Main layout shell with split viewport (header, scrollable message stream, and sticky input dock).
#[component]
fn ChatPane(chat: OpenChat) -> Element {
    let chats = use_chats();
    let mut music_ctx = use_music_context();
    use_clock();
    let OpenChat { mut messages, mut is_generating, draft: mut input_text, task: mut generation_task, agent, .. } = chat;

    use_effect(move || {
        let pending = music_ctx.pending_chat_prompt.read().clone();
        if let Some(prompt_text) = pending {
            input_text.set(prompt_text);
            music_ctx.pending_chat_prompt.set(None);
        }
    });

    let mut shown = use_signal(|| 0usize);
    use_effect(move || {
        let count = messages.read().len();
        scroll_to_end(count != *shown.peek());
        shown.set(count);
    });

    // Aborts active agent generation
    let mut stop_generation = move || {
        if let Some(task) = generation_task.write().take() {
            task.cancel();
        }
        agent.dismiss();
        is_generating.set(false);

        // Transition any active streaming messages to Sent so partial output is retained
        for msg in messages.write().iter_mut().filter(|m| m.status == MessageStatus::Streaming) {
            msg.status = MessageStatus::Sent;
            for tool in msg.tool_calls.iter_mut().filter(|t| t.output.is_none()) {
                tool.output = Some("Detenida; puede haberse ejecutado en parte.".to_string());
                tool.is_error = true;
            }
            msg.content.push_str(if msg.content.is_empty() { "(Respuesta detenida)" } else { " (detenida)" });
        }
        chats.save(chat);
    };

    // Submits the current input prompt and triggers the streaming agent loop
    let mut send_prompt = move |prompt: String| {
        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() || *is_generating.read() {
            return;
        }

        // Append user message
        messages.write().push(Message::user(&trimmed));

        // Comandos locales instantáneos de control musical (/play, /pause, /next, /prev, /music)
        let cmd_lower = trimmed.to_lowercase();
        if cmd_lower == "/play" || cmd_lower == "/pause" || cmd_lower == "/playpause" {
            trigger_music_action("play_pause", music_ctx.state);
            messages.write().push(Message::new(
                Role::Assistant,
                "♫ Comando multimedia enviado: **Reproducir / Pausar**.",
                MessageStatus::Sent,
            ));
            chats.save(chat);
            return;
        } else if cmd_lower == "/next" || cmd_lower == "/siguiente" {
            trigger_music_action("next", music_ctx.state);
            messages.write().push(Message::new(
                Role::Assistant,
                "⏭ Comando multimedia enviado: **Siguiente pista**.",
                MessageStatus::Sent,
            ));
            chats.save(chat);
            return;
        } else if cmd_lower == "/prev" || cmd_lower == "/previous" || cmd_lower == "/anterior" {
            trigger_music_action("previous", music_ctx.state);
            messages.write().push(Message::new(
                Role::Assistant,
                "⏮ Comando multimedia enviado: **Pista anterior**.",
                MessageStatus::Sent,
            ));
            chats.save(chat);
            return;
        } else if cmd_lower == "/music" || cmd_lower == "/musica" {
            let snap = music_ctx.state.read().clone();
            let reply = if let Some(ref tr) = snap.current_track {
                let state_str = if tr.is_playing { "Reproduciendo ahora" } else { "En pausa" };
                format!(
                    "🎵 **Estado Musical Detectado:**\n- **Aplicación:** {}\n- **Estado:** {}\n- **Canción:** {}\n- **Artista:** {}",
                    tr.source_app_name,
                    state_str,
                    tr.title,
                    if tr.artist.is_empty() { "Desconocido" } else { &tr.artist }
                )
            } else if !snap.running_apps.is_empty() {
                let apps_list: Vec<String> = snap.running_apps.iter().map(|a| a.name.clone()).collect();
                format!("🎵 **Aplicaciones de música abiertas:** {} (Sin reproducción activa).", apps_list.join(", "))
            } else {
                "🎵 No se detectan aplicaciones de música activas en este momento.".to_string()
            };
            messages.write().push(Message::new(Role::Assistant, reply, MessageStatus::Sent));
            chats.save(chat);
            return;
        }

        // Acotar el historial previo a los últimos 6 mensajes (tope de tokens de Kyo)
        let history: Vec<HistoryMessage> = {
            let msgs = messages.read();
            msgs.iter()
                .filter(|m| m.role == Role::User || matches!(m.role, Role::Assistant))
                .map(|m| HistoryMessage {
                    role: match m.role {
                        Role::User => "user".to_string(),
                        Role::Assistant => "assistant".to_string(),
                        _ => "user".to_string(),
                    },
                    content: m.content.clone(),
                })
                .rev()
                .take(6)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        };

        // Prepare placeholder for streaming assistant response
        let assistant_id = generate_unique_id();
        let placeholder = Message {
            id: assistant_id.clone(),
            role: Role::Assistant,
            content: String::new(),
            timestamp: current_timestamp_secs(),
            status: MessageStatus::Streaming,
            tool_calls: Vec::new(),
            sources: Vec::new(),
        };
        messages.write().push(placeholder);
        is_generating.set(true);
        // La pregunta queda guardada aunque se cierre la app antes de tener respuesta.
        chats.save(chat);

        let link = chat.link.peek().clone();
        let context = [link.context_line(), music_ctx.state.read().to_agent_context_line()];
        let prompt_clone = context.into_iter().flatten().chain([trimmed.clone()]).collect::<Vec<_>>().join("\n\n");
        let target_id = assistant_id.clone();
        // Con un modelo propio se habla directo con su proveedor, sin pasar por el backend de Kyō.
        // Solo recibe lo que se ve en el chat: ni la música que suena ni otro contexto añadido.
        let direct = crate::ai_providers::chat_choice()
            .map(|choice| (choice, crate::ai_providers::direct_history(&messages.peek())));

        // En la raíz: la respuesta sigue llegando aunque se cambie de vista o de conversación.
        let task = spawn_forever(async move {
            let res = match direct {
                Some((choice, history)) => {
                    agent.reply(choice, link, history, target_id.clone(), messages).await
                }
                None => stream_kyo_ask(prompt_clone, history, target_id.clone(), messages, is_generating).await,
            };

            if let Err(err) = res {
                eprintln!("[Kyo Stream Error] {err}");
                let mut msgs = messages.write();
                if let Some(msg) = msgs.iter_mut().find(|m| m.id == target_id) {
                    msg.status = MessageStatus::Error(err);
                }
            }

            // Garantizar estado inactivo al finalizar
            is_generating.set(false);
            generation_task.set(None);
            chats.save(chat);
        });

        generation_task.set(Some(task));
    };

    // Retira un mensaje enviado; si aún se está respondiendo, detiene antes la respuesta.
    let mut take_back = move |id: String| {
        if *is_generating.peek() {
            stop_generation();
        }
        chats.rewind(chat, &id)
    };
    let on_undo = move |id: String| {
        if let Some(text) = take_back(id) {
            let restored = before_draft(text, &input_text.peek());
            input_text.set(restored);
            focus_end(".ch-composer .ch-input");
        }
    };
    let on_edit = move |(id, text): (String, String)| {
        if take_back(id).is_some() {
            send_prompt(text);
        }
    };

    // Retry callback for failed messages
    let on_retry = move |failed_msg_id: String| {
        // Find failed message and its preceding user message
        let msgs = messages.read();
        let mut retry_prompt = None;
        let mut prev_user_msg_id = None;

        for (idx, msg) in msgs.iter().enumerate() {
            if msg.id == failed_msg_id && idx > 0 {
                if let Some(prev) = msgs.get(idx - 1) {
                    if prev.role == Role::User {
                        retry_prompt = Some(prev.content.clone());
                        prev_user_msg_id = Some(prev.id.clone());
                    }
                }
                break;
            }
        }
        drop(msgs);

        // Remove the failed message and its preceding user message (send_prompt will re-append it)
        messages.write().retain(|m| m.id != failed_msg_id && Some(&m.id) != prev_user_msg_id.as_ref());

        if let Some(prompt) = retry_prompt {
            send_prompt(prompt);
        }
    };

    rsx! {
        // High-performance bundled local stylesheet (0ms cold-start, 100% offline)
        document::Style {
            href: "chat-css".to_string(),
            {CHAT_CSS}
        }

        div {
            class: "ch-root",

            // Top Navigation / Agent Control Bar
            header {
                class: "dk-topbar",
                div {
                    class: "flex items-center gap-3",
                    div {
                        class: "dk-topbar-icon",
                        svg {
                            class: "dk-ic fill-none stroke-current stroke-2",
                            view_box: "0 0 24 24",
                            stroke_linecap: "round",
                            stroke_linejoin: "round",
                            path { d: "M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" }
                        }
                    }
                    h1 { class: "dk-topbar-title ch-title",
                        if chat.title.read().is_empty() { "Nueva conversación" } else { "{chat.title}" }
                    }
                    if *is_generating.read() {
                        span {
                            class: "dk-status-pill dk-status-info",
                            span { class: "dk-dot dk-dot-current animate-pulse" }
                            "Respondiendo…"
                        }
                    }
                }

                div {
                    class: "ch-header-actions",
                    crate::chats::LinkPicker { chat }
                    crate::ai_providers::ModelPicker {
                        slot: crate::ai_providers::ModelSlot::Chat,
                        disabled: *is_generating.read(),
                    }
                }
            }

            if let Some(problem) = chats.problem.read().as_ref() {
                p { class: "ch-column dk-field-error", role: "alert", "{problem}" }
            }

            // Middle Viewport: Scrollable Message List
            MessageList {
                messages,
                link: chat.link,
                on_retry,
                on_undo,
                on_edit,
            }

            crate::chat_agent::ChatPrompts { agent }

            // La IA de Kyō no usa herramientas del equipo: no hay nada que permitir.
            if crate::ai_providers::chat_choice().is_some() {
                div { class: "ch-mode",
                    div { class: "ch-column", crate::permission_mode::ModeBar { control: agent.mode } }
                }
            }

            // Bottom Dock: Sticky Input & Control Area
            ChatInput {
                input_text,
                is_generating,
                on_send: move |_| {
                    if *is_generating.peek() {
                        return;
                    }
                    let text = std::mem::take(&mut *input_text.write());
                    send_prompt(text);
                },
                on_stop: move |_| {
                    stop_generation();
                },
            }
        }
    }
}

// ============================================================================
// 3. MESSAGE VIEWPORT & LIST (MessageList)
// ============================================================================

/// Qué puede hacer la conversación según de qué trate y con qué modelo.
fn intro(link: &ChatLink) -> String {
    let name = link.name();
    match (crate::ai_providers::chat_choice(), link) {
        (Some(m), ChatLink::General) => format!(
            "Hablas con {m}, con tu API key. Puede buscar en internet y usar tu equipo; abajo eliges qué hace sin preguntar. Para que \
             trabaje sobre un proyecto, un espacio o una bóveda, elígelo arriba."
        ),
        (Some(m), ChatLink::Project { root, .. }) => format!(
            "Chat sobre el proyecto {name}. {m} puede leer {root}; abajo eliges qué más hace sin preguntar."
        ),
        (Some(m), _) => format!(
            "Chat sobre {name}. {m} lo consulta con las herramientas de tu cuenta de Kyō; lo que lea se envía a ese proveedor."
        ),
        (None, ChatLink::General) => {
            "Pregunta sobre tus espacios y bóvedas, pide código o dicta tu mensaje con el micrófono.".into()
        }
        (None, ChatLink::Project { .. }) => format!(
            "Chat sobre el proyecto {name}. La IA de Kyō no puede leer carpetas de tu equipo: para trabajar con sus \
             archivos, elige arriba un modelo propio."
        ),
        (None, _) => format!("Chat sobre {name}. La IA de Kyō lo tendrá en cuenta al buscar en tu cuenta."),
    }
}

/// Scrollable message viewport maintaining bottom anchor and auto-scrolling synchronization.
#[component]
pub fn MessageList(
    messages: Signal<Vec<Message>>,
    link: Signal<ChatLink>,
    on_retry: EventHandler<String>,
    on_undo: EventHandler<String>,
    /// Identificador del mensaje y su texto nuevo.
    on_edit: EventHandler<(String, String)>,
) -> Element {
    let msgs = messages.read();
    let last_user = msgs.iter().rposition(|m| m.role == Role::User);

    rsx! {
        main {
            id: "chat-scroll-container",
            class: "ch-scroll",

            if msgs.is_empty() {
                div {
                    class: "ch-empty",
                    h2 { "¿En qué trabajamos hoy?" }
                    p { "{intro(&link.read())}" }
                }
            } else {
                div {
                    class: "ch-column ch-thread",
                    for (i, message) in msgs.iter().enumerate() {
                        MessageBubble {
                            key: "{message.id}",
                            message: message.clone(),
                            is_last: last_user == Some(i),
                            on_retry,
                            on_undo,
                            on_edit,
                        }
                    }
                }
            }

            // Bottom scroll tracking anchor
            div { id: "chat-bottom-anchor", class: "h-px w-full" }
        }
    }
}

// ============================================================================
// 4. INDIVIDUAL MESSAGE BUBBLE (MessageBubble)
// ============================================================================

/// Individual message bubble with distinct styles for User, Assistant, and System roles.
#[component]
pub fn MessageBubble(
    message: Message,
    /// Es el último mensaje del usuario.
    is_last: bool,
    on_retry: EventHandler<String>,
    on_undo: EventHandler<String>,
    on_edit: EventHandler<(String, String)>,
) -> Element {
    match &message.role {
        Role::System(source) => rsx! {
            div {
                class: "flex justify-center my-3",
                div {
                    class: "flex items-center gap-2 px-3.5 py-1.5 rounded-full bg-zinc-900 border border-zinc-800 text-zinc-400 text-xs font-mono shadow-sm",
                    svg {
                        class: "w-3.5 h-3.5 text-zinc-500 fill-none stroke-current stroke-2",
                        view_box: "0 0 24 24",
                        circle { cx: "12", cy: "12", r: "10" }
                        line { x1: "12", y1: "16", x2: "12", y2: "12" }
                        line { x1: "12", y1: "8", x2: "12.01", y2: "8" }
                    }
                    span { class: "font-semibold text-zinc-300", "{source}:" }
                    span { "{message.content}" }
                }
            }
        },

        Role::User => rsx! {
            UserMessage {
                text: message.content.clone(),
                sent_at: message.timestamp,
                is_last,
                on_undo: {
                    let id = message.id.clone();
                    move |_| on_undo.call(id.clone())
                },
                on_edit: {
                    let id = message.id.clone();
                    move |text| on_edit.call((id.clone(), text))
                },
            }
        },

        Role::Assistant => rsx! {
            div {
                class: "ch-assistant",

                // Tool Calls Section (if any were invoked)
                for (i, tool) in message.tool_calls.iter().enumerate() {
                    ToolCallBadge {
                        key: "{i}",
                        tool: tool.clone(),
                    }
                }

                // Content or Streaming State
                if message.content.is_empty() && message.status == MessageStatus::Streaming {
                    div {
                        class: "ch-thinking",
                        span { class: "dk-dot dk-dot-info animate-pulse" }
                        "Kyō está pensando…"
                    }
                } else if !message.content.is_empty() {
                    div {
                        class: "ch-assistant-body",
                        FormattedMessageContent {
                            content: message.content.clone(),
                            is_streaming: message.status == MessageStatus::Streaming,
                        }
                    }
                }

                if !message.sources.is_empty() {
                    crate::chat_agent::SourceLinks { sources: message.sources.clone() }
                }

                // Error Resilience Banner
                if let MessageStatus::Error(err_msg) = &message.status {
                    div {
                        class: "ch-error",
                        svg {
                            class: "dk-ic fill-none stroke-current stroke-2",
                            view_box: "0 0 24 24",
                            stroke_linecap: "round",
                            circle { cx: "12", cy: "12", r: "10" }
                            line { x1: "12", y1: "8", x2: "12", y2: "12" }
                            line { x1: "12", y1: "16", x2: "12.01", y2: "16" }
                        }
                        div {
                            class: "ch-error-body",
                            span { class: "ch-error-title", "No se pudo completar la respuesta" }
                            p { class: "ch-error-detail", "{err_msg}" }
                            button {
                                class: "dk-btn dk-btn-secondary dk-btn-sm",
                                onclick: {
                                    let id = message.id.clone();
                                    move |_| on_retry.call(id.clone())
                                },
                                "Reintentar"
                            }
                        }
                    }
                }

                div { class: "ch-acts",
                    if !message.content.is_empty() && message.status != MessageStatus::Streaming {
                        CopyButton { text: message.content.clone() }
                    }
                    SentAt { at: message.timestamp }
                }
            }
        }
    }
}

// ============================================================================
// 5. TOOL CALL BADGE & DRAWER (ToolCallBadge)
// ============================================================================

/// Renders tool invocations with an expandable inspected drawer for arguments and output.
#[component]
pub fn ToolCallBadge(tool: ToolCall) -> Element {
    let mut is_expanded = use_signal(|| false);

    rsx! {
        div {
            class: "w-full rounded-xl bg-zinc-900 border border-zinc-800/80 overflow-hidden text-xs shadow-sm transition-all",
            button {
                class: "w-full px-3 py-2 flex items-center justify-between bg-zinc-900/70 hover:bg-zinc-800/60 transition-colors text-left font-mono",
                onclick: move |_| is_expanded.set(!is_expanded()),
                div {
                    class: "flex items-center gap-2",
                    span {
                        class: "px-1.5 py-0.5 rounded bg-amber-500/10 text-amber-400 border border-amber-500/20 text-[10px] font-semibold uppercase tracking-wider",
                        "Herramienta"
                    }
                    span { class: "text-zinc-200 font-semibold", "{tool.name}" }
                }
                div {
                    class: "flex items-center gap-2 text-zinc-400 text-[11px]",
                    if tool.is_error {
                        span { style: "color: var(--kyo-danger-fg)", "Falló" }
                    } else if tool.output.is_some() {
                        span { class: "text-emerald-400 flex items-center gap-1",
                            span { class: "w-1.5 h-1.5 rounded-full bg-emerald-400" }
                            "Completado"
                        }
                    } else {
                        span { class: "text-indigo-400 flex items-center gap-1",
                            span { class: "w-1.5 h-1.5 rounded-full bg-indigo-400 animate-pulse" }
                            "Ejecutando…"
                        }
                    }
                    span { class: "transform transition-transform text-zinc-500",
                        if is_expanded() { "▲" } else { "▼" }
                    }
                }
            }

            if is_expanded() {
                div {
                    class: "p-3 bg-zinc-950/70 border-t border-zinc-800/60 space-y-2 font-mono text-[11px]",
                    div {
                        span { class: "text-zinc-500 block mb-1 font-sans text-[10px] uppercase font-bold tracking-wider", "Argumentos" }
                        pre { class: "p-2 rounded-lg bg-zinc-900 text-zinc-300 overflow-x-auto border border-zinc-800", "{tool.args}" }
                    }
                    if let Some(output) = &tool.output {
                        div {
                            span { class: "text-zinc-500 block mb-1 font-sans text-[10px] uppercase font-bold tracking-wider", "Resultado" }
                            pre { class: "p-2 rounded-lg bg-zinc-900 text-emerald-400 overflow-x-auto border border-zinc-800", "{output}" }
                        }
                    }
                }
            }
        }
    }
}

// ============================================================================
// 6. FORMATTED MESSAGE CONTENT & STREAMING CURSOR
// ============================================================================

/// Splits text on `**` pairs into `(is_bold, text)` runs. An unclosed marker
/// (common mid-stream) is kept as literal text.
fn split_bold(text: &str) -> Vec<(bool, String)> {
    let parts: Vec<&str> = text.split("**").collect();
    let last = parts.len() - 1;
    parts
        .iter()
        .enumerate()
        .filter(|(i, p)| !p.is_empty() || (i % 2 == 1 && *i == last))
        .map(|(i, p)| match (i % 2 == 1, i == last) {
            (true, false) => (true, p.to_string()),
            (true, true) => (false, format!("**{p}")),
            _ => (false, p.to_string()),
        })
        .collect()
}

#[cfg(test)]
mod format_tests {
    use super::split_bold;

    #[test]
    fn splits_bold_and_keeps_unclosed_marker() {
        assert_eq!(
            split_bold("a **b** c"),
            vec![(false, "a ".into()), (true, "b".into()), (false, " c".into())]
        );
        assert_eq!(split_bold("a **b"), vec![(false, "a ".into()), (false, "**b".into())]);
        assert_eq!(split_bold(""), vec![]);
    }
}

/// Renders text with basic code block awareness and an active streaming pulse cursor.
#[component]
pub fn FormattedMessageContent(content: String, is_streaming: bool) -> Element {
    // Parse content for markdown triple backtick code fences: ```lang ... ```
    let parts: Vec<&str> = content.split("```").collect();

    rsx! {
        div {
            class: "space-y-3 whitespace-pre-wrap leading-relaxed",
            for (idx, part) in parts.iter().enumerate() {
                if idx % 2 == 1 {
                    {
                        let (lang, code_text) = if let Some((first_line, rest)) = part.split_once('\n') {
                            let trimmed_lang = first_line.trim();
                            if !trimmed_lang.is_empty() && trimmed_lang.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '+' || c == '#') {
                                (trimmed_lang, rest)
                            } else {
                                ("code", *part)
                            }
                        } else {
                            ("code", *part)
                        };

                        rsx! {
                            div {
                                class: "my-2 rounded-xl bg-zinc-950 border border-zinc-800 overflow-hidden text-xs font-mono shadow-sm",
                                div {
                                    class: "px-3 py-1.5 bg-zinc-900/90 border-b border-zinc-800 flex justify-between items-center text-zinc-400 text-[11px]",
                                    span { "{lang}" }
                                }
                                pre {
                                    class: "p-3 overflow-x-auto text-zinc-200 leading-normal",
                                    code { "{code_text.trim()}" }
                                }
                            }
                        }
                    }
                } else {
                    // Normal text segment
                    span {
                        for (i, (bold, text)) in split_bold(part).into_iter().enumerate() {
                            if bold {
                                strong { key: "{i}", "{text}" }
                            } else {
                                span { key: "{i}", "{text}" }
                            }
                        }
                    }
                }
            }

            // Blinking cursor during token generation
            if is_streaming {
                span {
                    class: "inline-block w-2 h-4 ml-1 align-middle bg-indigo-400 animate-pulse rounded-[1px]",
                }
            }
        }
    }
}

// ============================================================================
// 7. CHAT INPUT BAR & GENERATION CONTROLS (ChatInput)
// ============================================================================

/// Textarea with keyboard handling (Enter to submit, Shift+Enter for newline), dynamic Stop button and Real-Time Voice Transcription (STT).
#[component]
pub fn ChatInput(
    mut input_text: Signal<String>,
    is_generating: Signal<bool>,
    on_send: EventHandler<()>,
    on_stop: EventHandler<()>,
) -> Element {
    let generating = *is_generating.read();
    let current_val = input_text.read().clone();
    let has_text = !current_val.trim().is_empty();

    let mut voice_state = use_hook(VoiceState::new);
    let music_ctx = use_music_context();
    let music_snap = music_ctx.state.read().clone();
    let is_listening = *voice_state.is_listening.read();
    let interim = voice_state.interim_transcript.read().clone();
    let err_opt = voice_state.speech_error.read().clone();
    let audio_lvl = *voice_state.audio_level.read();
    let current_lang = voice_state.lang.read().clone();

    use_drop(move || {
        let _ = document::eval("if (window.__kyo_stop_speech) { window.__kyo_stop_speech(); }");
    });

    rsx! {
        footer {
            class: "ch-dock",
            div {
                class: "ch-column",

                // Banner de Contexto Musical Activo (Spotify / SMTC)
                if let Some(ref tr) = music_snap.current_track {
                    div {
                        class: "chat-music-banner select-none",
                        div {
                            class: "chat-music-left",
                            span {
                                class: if tr.is_playing {
                                    "chat-music-badge"
                                } else {
                                    "chat-music-badge is-paused"
                                },
                                span {
                                    class: if tr.is_playing {
                                        "sidebar-music-dot is-playing animate-pulse"
                                    } else {
                                        "sidebar-music-dot"
                                    }
                                }
                                "{tr.source_app_name}"
                            }
                            div {
                                class: "chat-music-track",
                                span {
                                    class: "chat-music-track-title",
                                    "{tr.title}"
                                }
                                if !tr.artist.is_empty() {
                                    span {
                                        class: "chat-music-track-artist",
                                        "· {tr.artist}"
                                    }
                                }
                            }
                        }
                        div {
                            class: "chat-music-actions",
                            button {
                                type: "button",
                                class: "chat-music-icon-btn",
                                title: "Pista anterior",
                                onclick: move |_| trigger_music_action("previous", music_ctx.state),
                                svg {
                                    class: "w-3 h-3 fill-none stroke-current stroke-2",
                                    view_box: "0 0 24 24",
                                    polygon { points: "19 20 9 12 19 4 19 20" }
                                    line { x1: "5", y1: "19", x2: "5", y2: "5" }
                                }
                            }
                            button {
                                type: "button",
                                class: "chat-music-icon-btn",
                                title: if tr.is_playing { "Pausar" } else { "Reproducir" },
                                onclick: move |_| trigger_music_action("play_pause", music_ctx.state),
                                if tr.is_playing {
                                    svg {
                                        class: "w-3 h-3 fill-current text-emerald-400",
                                        view_box: "0 0 24 24",
                                        rect { x: "6", y: "5", width: "4", height: "14", rx: "1" }
                                        rect { x: "14", y: "5", width: "4", height: "14", rx: "1" }
                                    }
                                } else {
                                    svg {
                                        class: "w-3 h-3 fill-current text-indigo-400",
                                        view_box: "0 0 24 24",
                                        polygon { points: "6 4 20 12 6 20 6 4" }
                                    }
                                }
                            }
                            button {
                                type: "button",
                                class: "chat-music-icon-btn",
                                title: "Siguiente pista",
                                onclick: move |_| trigger_music_action("next", music_ctx.state),
                                svg {
                                    class: "w-3 h-3 fill-none stroke-current stroke-2",
                                    view_box: "0 0 24 24",
                                    polygon { points: "5 4 15 12 5 20 5 4" }
                                    line { x1: "19", y1: "5", x2: "19", y2: "19" }
                                }
                            }
                            {
                                let song_t = tr.title.clone();
                                let song_a = tr.artist.clone();
                                rsx! {
                                    button {
                                        type: "button",
                                        class: "chat-music-ask-btn",
                                        title: "Preguntar a Kyo sobre esta canción",
                                        onclick: move |_| {
                                            let q = if song_a.is_empty() {
                                                format!("Estoy escuchando \"{song_t}\". ¿Qué me puedes contar sobre esta canción o qué me recomiendas parecido?")
                                            } else {
                                                format!("Estoy escuchando \"{song_t}\" de {song_a}. ¿Qué me puedes contar sobre esta canción y qué temas similares me recomiendas?")
                                            };
                                            input_text.set(q);
                                        },
                                        svg {
                                            class: "w-3 h-3 fill-none stroke-current stroke-2",
                                            view_box: "0 0 24 24",
                                            path { d: "M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" }
                                        }
                                        span { "Preguntar a Kyo" }
                                    }
                                }
                            }
                        }
                    }
                }

                // Banner de Error de Reconocimiento de Voz
                if let Some(err_msg) = err_opt {
                    div {
                        class: "flex items-center justify-between p-2.5 px-3.5 rounded-xl bg-rose-950/70 border border-rose-800/60 text-rose-200 text-xs shadow-md animate-fade-in",
                        div {
                            class: "flex items-center gap-2",
                            svg {
                                class: "w-4 h-4 text-rose-400 flex-none fill-none stroke-current stroke-2",
                                view_box: "0 0 24 24",
                                circle { cx: "12", cy: "12", r: "10" }
                                line { x1: "12", y1: "8", x2: "12", y2: "12" }
                                line { x1: "12", y1: "16", x2: "12.01", y2: "16" }
                            }
                            span { class: "font-medium leading-normal", "{err_msg}" }
                        }
                        button {
                            class: "text-rose-400 hover:text-white p-1 rounded-lg transition-colors cursor-pointer",
                            title: "Cerrar advertencia",
                            onclick: move |_| voice_state.speech_error.set(None),
                            svg {
                                class: "w-3.5 h-3.5 fill-none stroke-current stroke-2",
                                view_box: "0 0 24 24",
                                line { x1: "18", y1: "6", x2: "6", y2: "18" }
                                line { x1: "6", y1: "6", x2: "18", y2: "18" }
                            }
                        }
                    }
                }

                // Banner Activo de Transcripción en Tiempo Real
                if is_listening {
                    div {
                        class: "flex items-center justify-between px-3.5 py-2 rounded-xl bg-zinc-900/95 border border-rose-500/40 text-xs shadow-md backdrop-blur-md animate-fade-in",
                        div {
                            class: "flex items-center gap-2.5 min-w-0 flex-1 mr-2",
                            div {
                                class: "relative flex items-center justify-center w-3 h-3 flex-none",
                                span { class: "absolute w-full h-full rounded-full bg-rose-500 animate-ping opacity-75" }
                                span { class: "relative w-2 h-2 rounded-full bg-rose-500" }
                            }
                            span {
                                class: "font-semibold text-rose-300 font-mono text-[11px] uppercase tracking-wider flex-none",
                                "Voz Activa"
                            }
                            AudioWaveBars { level: audio_lvl }
                            if !interim.is_empty() {
                                span {
                                    class: "voice-interim-preview truncate text-zinc-200 text-xs pl-2 border-l border-zinc-700/60 font-sans",
                                    "\"{interim}\""
                                }
                            } else {
                                span {
                                    class: "text-zinc-500 text-xs italic pl-2 border-l border-zinc-700/60 truncate font-sans",
                                    "Escuchando... habla al micrófono"
                                }
                            }
                        }
                        div {
                            class: "flex items-center gap-2 flex-none",
                            button {
                                class: "px-2 py-0.5 rounded-md bg-zinc-800 hover:bg-zinc-700 text-zinc-300 text-[11px] font-mono border border-zinc-700 transition-colors cursor-pointer",
                                title: "Cambiar idioma (Español / Inglés)",
                                onclick: move |_| {
                                    let next_lang = if current_lang == "es-ES" { "en-US" } else { "es-ES" };
                                    voice_state.lang.set(next_lang.to_string());
                                    stop_transcription(voice_state);
                                    start_transcription(voice_state, input_text);
                                },
                                if current_lang == "es-ES" { "ES" } else { "EN" }
                            }
                            button {
                                class: "flex items-center gap-1 px-2.5 py-1 rounded-lg bg-rose-950/80 hover:bg-rose-900 text-rose-300 border border-rose-700/50 text-xs font-medium transition-colors cursor-pointer",
                                onclick: move |_| stop_transcription(voice_state),
                                "Detener"
                            }
                        }
                    }
                }

                div {
                    class: "ch-composer",

                    // Textarea Input
                    textarea {
                        class: "ch-input",
                        placeholder: if generating {
                            "Kyō está respondiendo…"
                        } else if is_listening {
                            "Escuchando tu voz…"
                        } else {
                            "Escribe a Kyō…"
                        },
                        value: "{current_val}",
                        rows: "1",
                        disabled: generating,
                        oninput: move |evt| input_text.set(evt.value()),
                        onkeydown: move |evt: KeyboardEvent| {
                            if evt.key() == Key::Enter && !evt.modifiers().shift() {
                                evt.prevent_default();
                                if is_listening {
                                    stop_transcription(voice_state);
                                }
                                if has_text && !generating {
                                    on_send.call(());
                                }
                            }
                        }
                    }

                    // Dynamic Submit / Stop / Voice Controls
                    div {
                        class: "flex-none flex items-center gap-1",

                        // Botón de Micrófono (Dictado por Voz en Tiempo Real)
                        button {
                            type: "button",
                            class: if is_listening {
                                "ch-round-btn is-recording voice-recording-btn"
                            } else {
                                "ch-round-btn"
                            },
                            disabled: generating,
                            title: if is_listening {
                                "Detener dictado por voz"
                            } else {
                                "Dictar por voz (Transcripción en tiempo real)"
                            },
                            onclick: move |_| {
                                if is_listening {
                                    stop_transcription(voice_state);
                                } else {
                                    start_transcription(voice_state, input_text);
                                }
                            },
                            svg {
                                class: "w-4 h-4 fill-none stroke-current stroke-2",
                                view_box: "0 0 24 24",
                                path { d: "M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3z" }
                                path { d: "M19 10v2a7 7 0 0 1-14 0v-2" }
                                line { x1: "12", y1: "19", x2: "12", y2: "22" }
                                line { x1: "8", y1: "22", x2: "16", y2: "22" }
                            }
                        }

                        // Botón Enviar / Detener Generación
                        if generating {
                            button {
                                class: "ch-round-btn is-send",
                                title: "Detener respuesta",
                                onclick: move |_| on_stop.call(()),
                                svg {
                                    class: "w-3.5 h-3.5 fill-current",
                                    view_box: "0 0 24 24",
                                    rect { x: "6", y: "6", width: "12", height: "12", rx: "2" }
                                }
                            }
                        } else {
                            button {
                                class: "ch-round-btn is-send",
                                title: "Enviar mensaje",
                                disabled: !has_text,
                                onclick: move |_| {
                                    if is_listening {
                                        stop_transcription(voice_state);
                                    }
                                    if has_text {
                                        on_send.call(());
                                    }
                                },
                                svg {
                                    class: "w-4 h-4 fill-none stroke-current stroke-2",
                                    view_box: "0 0 24 24",
                                    stroke_linecap: "round",
                                    stroke_linejoin: "round",
                                    path { d: "M12 19V5M5 12l7-7 7 7" }
                                }
                            }
                        }
                    }
                }

                // Footer Prompt Hints
                div {
                    class: "ch-hints",
                    span { "Enter para enviar" }
                    span { "Mayús + Enter para nueva línea" }
                }
            }
        }
    }
}

// ============================================================================
// 8. KYO BACKEND CLIENT (HTTP / SSE STREAMING)
// ============================================================================

/// Resuelve la URL base: Sidecar local (si KYO_SIDECAR_PORT está presente) o Cloud Upstream configurado.
pub fn resolve_api_base() -> String {
    if let Ok(port) = std::env::var("KYO_SIDECAR_PORT") {
        if let Ok(p) = port.trim().parse::<u16>() {
            return format!("http://127.0.0.1:{p}/api/v1");
        }
    }
    let base = crate::settings::load_server_url();
    let clean = base.trim().trim_end_matches('/');
    if clean.ends_with("/api/v1") {
        clean.to_string()
    } else {
        format!("{clean}/api/v1")
    }
}

/// Obtiene el token de autenticación desencriptado desde la caché en memoria / DPAPI (`%APPDATA%/kyo/session.json`).
pub fn resolve_jwt_token() -> Option<String> {
    let tok = crate::settings::load_auth_token();
    if tok.is_empty() {
        None
    } else {
        Some(tok)
    }
}

/// Consume el endpoint de streaming de IA de Kyo (POST /api/v1/ai/ask/stream) en tiempo real.
pub async fn stream_kyo_ask(
    prompt: String,
    history: Vec<HistoryMessage>,
    target_msg_id: String,
    mut messages: Signal<Vec<Message>>,
    mut is_generating: Signal<bool>,
) -> Result<(), String> {
    let api_base = resolve_api_base();
    let token = resolve_jwt_token().unwrap_or_default();
    let url = format!("{api_base}/ai/ask/stream");

    let payload = AskRequest {
        question: prompt,
        use_context: true,
        history,
    };

    let client = crate::settings::shared_stream_client();
    let mut req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream");

    if !token.is_empty() {
        req = req.header("Authorization", format!("Bearer {token}"));
    }

    let response = req
        .json(&payload)
        .send()
        .await
        .map_err(|e| {
            is_generating.set(false);
            format!("Error conectando con {url}: {e}")
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let err_text = response.text().await.unwrap_or_default();
        is_generating.set(false);
        return Err(format!("Error {status}: {err_text}"));
    }

    let mut event_stream = response.bytes_stream().eventsource();

    while let Some(event_res) = event_stream.next().await {
        match event_res {
            Ok(event) => {
                match event.event.as_str() {
                    // Fragmentos de texto en tiempo real
                    "delta" => {
                        if let Ok(delta) = serde_json::from_str::<DeltaPayload>(&event.data) {
                            let mut msgs = messages.write();
                            if let Some(msg) = msgs.iter_mut().find(|m| m.id == target_msg_id) {
                                msg.content.push_str(&delta.text);
                            }
                            drop(msgs);
                        }
                    }

                    // Fuentes RAG encontradas en el workspace
                    "sources" => {
                        if let Ok(src_data) = serde_json::from_str::<SourcesPayload>(&event.data) {
                            println!("[Kyo RAG Sources] {} fuentes encontradas", src_data.sources.len());
                        }
                    }

                    // Acciones / Tool calls de agentes ejecutadas en segundo plano
                    "actions" => {
                        if let Ok(actions) = serde_json::from_str::<ActionsPayload>(&event.data) {
                            let mut msgs = messages.write();
                            if let Some(msg) = msgs.iter_mut().find(|m| m.id == target_msg_id) {
                                for act in actions.actions {
                                    let tool_name = act
                                        .get("tool")
                                        .and_then(|t| t.as_str())
                                        .unwrap_or("tool")
                                        .to_string();
                                    msg.tool_calls.push(ToolCall {
                                        id: generate_unique_id(),
                                        tool: tool_name.clone(),
                                        name: tool_name,
                                        args: act.to_string(),
                                        output: None,
                                        is_error: false,
                                    });
                                }
                            }
                            drop(msgs);
                        }
                    }

                    // Acción MCP propuesta esperando confirmación humana
                    "pending" => {
                        if let Ok(pending_val) = serde_json::from_str::<serde_json::Value>(&event.data) {
                            println!("[Kyo Pending Action] Requiere confirmación: {:?}", pending_val);
                            let mut msgs = messages.write();
                            if let Some(msg) = msgs.iter_mut().find(|m| m.id == target_msg_id) {
                                msg.tool_calls.push(ToolCall {
                                    id: generate_unique_id(),
                                    tool: "mcp_pending_confirmation".to_string(),
                                    name: "mcp_pending_confirmation".to_string(),
                                    args: pending_val.to_string(),
                                    output: Some("Acción en espera de confirmación del usuario.".to_string()),
                                    is_error: false,
                                });
                            }
                            drop(msgs);
                        }
                    }

                    // Fin del stream: actualizar mensaje y desactivar bandera de generación
                    "done" => {
                        let mut msgs = messages.write();
                        if let Some(msg) = msgs.iter_mut().find(|m| m.id == target_msg_id) {
                            if let Ok(done) = serde_json::from_str::<DonePayload>(&event.data) {
                                // Fallback: si el texto consolidado viene en done (respuestas en caché)
                                if msg.content.trim().is_empty() {
                                    if let Some(answer) = done.answer {
                                        msg.content = answer;
                                    }
                                }
                            }
                            msg.status = MessageStatus::Sent;
                        }
                        drop(msgs);
                        is_generating.set(false);
                        break;
                    }

                    // Error retornado desde el backend
                    "error" => {
                        is_generating.set(false);
                        if let Ok(err_payload) = serde_json::from_str::<ErrorPayload>(&event.data) {
                            return Err(err_payload.error);
                        } else {
                            return Err(format!("Error SSE: {}", event.data));
                        }
                    }

                    _ => {}
                }
            }
            Err(err) => {
                eprintln!("[Kyo SSE Stream Error] {err}");
            }
        }
    }

    is_generating.set(false);
    Ok(())
}
