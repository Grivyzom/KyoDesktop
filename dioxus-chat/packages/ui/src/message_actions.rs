//! Mensajes del usuario y sus acciones (copiar, editar, deshacer), comunes a «Chat» y «Agente».

use crate::chat::current_timestamp_secs;
use crate::dashboard::Icon;
use dioxus::prelude::*;

const ICON_COPY: &str = "M9 9h11v11H9zM5 15H4V4h11v1";
const ICON_CHECK: &str = "M20 6 9 17l-5-5";
const ICON_EDIT: &str = "M12 20h9M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z";
const ICON_UNDO: &str = "M9 14 4 9l5-5M4 9h10.5a5.5 5.5 0 0 1 0 11H11";

/// Enfoca un cuadro de texto con el cursor al final, tras dar tiempo a que se pinte (un cuadro
/// desactivado no admite el foco).
pub(crate) fn focus_end(selector: &str) {
    let _ = document::eval(&format!(
        "setTimeout(() => {{ const e = document.querySelector('{selector}'); \
         if (e) {{ e.focus(); e.setSelectionRange(e.value.length, e.value.length); }} }}, 80);"
    ));
}

/// Texto recuperado, delante de lo que ya hubiera escrito en el cuadro.
pub(crate) fn before_draft(text: String, draft: &str) -> String {
    if draft.trim().is_empty() {
        text
    } else {
        format!("{text}\n\n{draft}")
    }
}

static NOW: GlobalSignal<u64> = Signal::global(current_timestamp_secs);

/// Mantiene al día los «Hace 5 minutos» mientras la vista esté abierta.
pub(crate) fn use_clock() {
    use_future(|| async {
        loop {
            *NOW.write() = current_timestamp_secs();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    });
}

/// `None` a partir de una semana: ahí dice más la fecha.
fn elapsed(secs: u64) -> Option<String> {
    let (n, one, many) = match secs {
        0..60 => return Some("Ahora".into()),
        60..3_600 => (secs / 60, "minuto", "minutos"),
        3_600..86_400 => (secs / 3_600, "hora", "horas"),
        86_400..604_800 => (secs / 86_400, "día", "días"),
        _ => return None,
    };
    Some(format!("Hace {n} {}", if n == 1 { one } else { many }))
}

/// Cuándo se envió; la fecha exacta sale al pasar el cursor.
#[component]
pub fn SentAt(
    /// Segundos Unix.
    at: u64,
) -> Element {
    let Some(time) = crate::chats::local_time(at) else { return rsx! {} };
    let label = elapsed(NOW().saturating_sub(at)).unwrap_or_else(|| time.format("%d/%m/%Y").to_string());
    let exact = time.format("%d/%m/%Y %H:%M");
    rsx! {
        span { class: "ch-time", title: "{exact}", "{label}" }
    }
}

#[component]
pub fn CopyButton(text: String) -> Element {
    // `Some(Ok)`: recién copiado.
    let mut outcome = use_signal(|| None::<Result<(), String>>);
    let mut clicks = use_signal(|| 0u32);
    let copy = move |_| {
        let text = text.clone();
        clicks += 1;
        let click = *clicks.peek();
        spawn(async move {
            let result = tokio::task::spawn_blocking(move || crate::terminal_backend::write_clipboard(text)).await;
            outcome.set(Some(result.unwrap_or_else(|e| Err(e.to_string()))));
            tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
            if *clicks.peek() == click {
                outcome.set(None);
            }
        });
    };
    let (class, label, icon) = match &*outcome.read() {
        None => ("ch-act", "Copiar".to_string(), ICON_COPY),
        Some(Ok(())) => ("ch-act is-done", "Copiado".to_string(), ICON_CHECK),
        Some(Err(e)) => ("ch-act is-error", e.clone(), ICON_COPY),
    };
    let done = outcome.read().is_some();
    rsx! {
        button { r#type: "button", class, title: "{label}", aria_label: "{label}", onclick: copy, Icon { d: icon } }
        span { class: "ch-act-status", role: "status", if done { "{label}" } }
    }
}

#[component]
pub fn UserMessage(
    text: String,
    /// Segundos Unix, si se sabe.
    sent_at: Option<u64>,
    /// Es el último del usuario: se puede deshacer.
    is_last: bool,
    on_undo: EventHandler<()>,
    on_edit: EventHandler<String>,
) -> Element {
    // Texto original y el que se está escribiendo. Si el original ya no es este mensaje, no cuenta.
    let mut editing = use_signal(|| None::<(String, String)>);
    let draft = editing.read().as_ref().filter(|(original, _)| *original == text).map(|(_, draft)| draft.clone());

    if let Some(draft) = draft {
        let original = text.clone();
        let mut submit = move || {
            let edited = editing.peek().as_ref().map(|(_, d)| d.trim().to_string()).unwrap_or_default();
            if !edited.is_empty() {
                editing.set(None);
                on_edit.call(edited);
            }
        };
        return rsx! {
            div { class: "ch-user",
                div { class: "ch-edit",
                    textarea {
                        id: "ch-edit-input",
                        class: "ch-input",
                        rows: "1",
                        aria_label: "Editar mensaje",
                        value: "{draft}",
                        onmounted: move |_| focus_end("#ch-edit-input"),
                        oninput: move |e| editing.set(Some((original.clone(), e.value()))),
                        onkeydown: move |e: KeyboardEvent| {
                            if e.is_composing() {
                                return;
                            }
                            if e.key() == Key::Escape {
                                editing.set(None);
                            } else if e.key() == Key::Enter && !e.modifiers().shift() {
                                e.prevent_default();
                                submit();
                            }
                        },
                    }
                    div { class: "ch-edit-foot",
                        span { class: "ch-time",
                            "Al enviar se quitan las respuestas y mensajes posteriores. Lo ya hecho en tu equipo no se revierte."
                        }
                        button {
                            r#type: "button",
                            class: "dk-btn dk-btn-secondary dk-btn-sm",
                            onclick: move |_| editing.set(None),
                            "Cancelar"
                        }
                        button {
                            r#type: "button",
                            class: "dk-btn dk-btn-primary dk-btn-sm",
                            disabled: draft.trim().is_empty(),
                            onclick: move |_| submit(),
                            "Enviar"
                        }
                    }
                }
            }
        };
    }

    rsx! {
        div { class: "ch-user",
            div { class: "ch-user-bubble", "{text}" }
            div { class: "ch-acts",
                CopyButton { text: text.clone() }
                button {
                    r#type: "button",
                    class: "ch-act",
                    title: "Editar y volver a enviar",
                    aria_label: "Editar y volver a enviar",
                    onclick: move |_| editing.set(Some((text.clone(), text.clone()))),
                    Icon { d: ICON_EDIT }
                }
                if is_last {
                    button {
                        r#type: "button",
                        class: "ch-act",
                        title: "Deshacer: quita el mensaje y su respuesta, y devuelve el texto al cuadro. No revierte lo ya hecho en tu equipo.",
                        aria_label: "Deshacer el envío",
                        onclick: move |_| on_undo.call(()),
                        Icon { d: ICON_UNDO }
                    }
                }
                if let Some(at) = sent_at {
                    SentAt { at }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_time_reads_naturally() {
        let cases = [(0, "Ahora"), (59, "Ahora"), (60, "Hace 1 minuto"), (3_599, "Hace 59 minutos"), (3_600, "Hace 1 hora"),
            (13 * 3_600 + 5, "Hace 13 horas"), (86_400, "Hace 1 día"), (604_799, "Hace 6 días")];
        for (secs, text) in cases {
            assert_eq!(elapsed(secs).as_deref(), Some(text));
        }
        assert_eq!(elapsed(604_800), None);
    }

    #[test]
    fn recovered_text_keeps_the_draft() {
        assert_eq!(before_draft("hola".into(), " \n"), "hola");
        assert_eq!(before_draft("hola".into(), "y esto"), "hola\n\ny esto");
    }
}
