//! Formulario seguro con el que el agente pide iniciar sesión.

use dioxus::prelude::*;
use kyo_harness::{CredentialKind, CredentialRequest, Credentials, Secret};

/// Pide datos de acceso. Primero una tarjeta y luego el formulario: si se abriera solo, podría recibir
/// lo que el usuario estuviera escribiendo.
#[component]
pub fn CredentialCard(request: CredentialRequest, on_done: EventHandler<Option<Credentials>>) -> Element {
    let mut open = use_signal(|| false);
    let mut show = use_signal(|| false);
    let site = request.origin.strip_prefix("https://").unwrap_or(&request.origin).to_string();
    let title = format!("Datos de inicio de sesión para {site}");
    let fields = request.fields.clone();

    // Los campos no se enlazan a ningún estado: su valor solo sale de la página al enviar.
    let submit = move |e: FormEvent| {
        e.prevent_default();
        let mut values = e.values();
        let given = fields
            .iter()
            .map(|kind| {
                let at = values.iter().position(|(name, _)| name == credential_field(*kind).0)?;
                match values.swap_remove(at).1 {
                    FormValue::Text(text) if !text.is_empty() => Some((*kind, Secret::new(text))),
                    _ => None,
                }
            })
            .collect::<Option<Vec<_>>>();
        if let Some(given) = given {
            on_done.call(Some(Credentials(given)));
        }
    };

    rsx! {
        section { class: "ag-approval", role: "alertdialog", aria_label: "{title}",
            strong { "{title}" }
            span { class: "ag-cred-note", "El agente necesita iniciar sesión. No escribas la contraseña en el chat." }
            div { class: "ag-approval-actions",
                button { class: "dk-btn dk-btn-primary dk-btn-sm", onclick: move |_| open.set(true), "Ingresar datos de inicio de sesión" }
                button { class: "dk-btn dk-btn-secondary dk-btn-sm", onclick: move |_| on_done.call(None), "Ahora no" }
            }
        }
        if open() {
            div { class: "md-modal-backdrop ag-cred-backdrop",
                onkeydown: move |e: KeyboardEvent| if e.key() == Key::Escape { open.set(false) },
                form {
                    class: "md-modal",
                    role: "dialog",
                    aria_modal: "true",
                    aria_label: "{title}",
                    autocomplete: "off",
                    onsubmit: submit,
                    h3 { class: "ag-cred-title", "{title}" }
                    code { class: "ag-cred-url", "{request.url}" }
                    p { class: "ag-cred-note",
                        "Lo que escribas va directo a esta dirección. El modelo no lo ve y Kyō no lo guarda. \
                         La sesión iniciada se olvida al cerrar la del agente."
                    }
                    for (i, kind) in request.fields.iter().copied().enumerate() {
                        label { key: "{i}", class: "md-field",
                            span { {credential_field(kind).1} }
                            input {
                                class: "dashboard-input dk-input-plain",
                                name: credential_field(kind).0,
                                r#type: if kind == CredentialKind::Password && !show() { "password" } else { "text" },
                                required: true,
                                autocomplete: "off",
                                autocapitalize: "off",
                                spellcheck: "false",
                                onmounted: move |e| async move {
                                    if i == 0 {
                                        let _ = e.set_focus(true).await;
                                    }
                                },
                            }
                        }
                    }
                    if request.fields.contains(&CredentialKind::Password) {
                        label { class: "md-check",
                            input { r#type: "checkbox", checked: show(), onchange: move |e| show.set(e.checked()) }
                            "Mostrar contraseña"
                        }
                    }
                    div { class: "md-modal-actions",
                        button { r#type: "button", class: "dk-btn dk-btn-secondary", onclick: move |_| open.set(false), "Cerrar" }
                        button { r#type: "submit", class: "dk-btn dk-btn-primary", "Enviar" }
                    }
                }
            }
        }
    }
}

/// Nombre interno y etiqueta de cada campo.
fn credential_field(kind: CredentialKind) -> (&'static str, &'static str) {
    match kind {
        CredentialKind::Username => ("username", "Nombre de usuario"),
        CredentialKind::Password => ("password", "Contraseña"),
        CredentialKind::Code => ("code", "Código de verificación"),
    }
}
