//! Modo de permisos del chat y del agente: estado, selector y último elegido.

use crate::settings::{get_kyo_data_dir, write_json_atomic};
use dioxus::core::ScopeId;
use dioxus::prelude::*;
use kyo_harness::{ModeSwitch, PermissionMode};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq)]
pub enum ModeSlot {
    Chat,
    Agent,
}

/// Con qué modo empiezan las conversaciones nuevas.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    chat: PermissionMode,
    agent: PermissionMode,
}

impl Saved {
    fn path() -> Option<PathBuf> {
        get_kyo_data_dir().map(|d| d.join("permission_modes.json"))
    }

    /// Ante cualquier problema, el modo que pregunta.
    fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn slot(&mut self, slot: ModeSlot) -> &mut PermissionMode {
        match slot {
            ModeSlot::Chat => &mut self.chat,
            ModeSlot::Agent => &mut self.agent,
        }
    }
}

/// Modo de una conversación. Se puede cambiar mientras el agente trabaja.
#[derive(Clone, Copy, PartialEq)]
pub struct ModeControl {
    slot: ModeSlot,
    shown: Signal<PermissionMode>,
    shared: Signal<ModeSwitch>,
}

impl ModeControl {
    pub fn new(slot: ModeSlot) -> Self {
        let mode = *Saved::load().slot(slot);
        Self {
            slot,
            shown: Signal::new_in_scope(mode, ScopeId::ROOT),
            shared: Signal::new_in_scope(mode.into(), ScopeId::ROOT),
        }
    }

    /// El que lee el agente.
    pub fn switch(&self) -> ModeSwitch {
        self.shared.peek().clone()
    }

    fn set(mut self, mode: PermissionMode) {
        self.shared.peek().set(mode);
        self.shown.set(mode);
        let mut saved = Saved::load();
        *saved.slot(self.slot) = mode;
        let result = Saved::path()
            .ok_or("No se encontró la carpeta de datos del usuario".to_string())
            .and_then(|p| write_json_atomic(&p, &serde_json::to_string_pretty(&saved).map_err(|e| e.to_string())?));
        if let Err(e) = result {
            // El modo ya vale para esta conversación; solo no se recordará.
            eprintln!("[Modo de permisos] {e}");
        }
    }
}

const MODES: [(PermissionMode, &str, &str); 4] = [
    (PermissionMode::Plan, "Plan", "Solo lee: no cambia ni ejecuta nada."),
    (PermissionMode::Ask, "Manual", "Pide permiso antes de editar o ejecutar."),
    (PermissionMode::AcceptEdits, "Aceptar ediciones", "Edita archivos sin preguntar; pide permiso para ejecutar."),
    (
        PermissionMode::Auto,
        "Automático",
        "Trabaja sin preguntar. La IA revisa cada ejecución, lo que gasta más tokens, y puede equivocarse. Lo delicado se pregunta.",
    ),
];

#[component]
pub fn ModeBar(control: ModeControl) -> Element {
    let current = *control.shown.read();
    let help = MODES.iter().find(|m| m.0 == current).map_or("", |m| m.2);
    rsx! {
        div { class: "ag-mode",
            div { class: "sb-segmented", role: "group", aria_label: "Modo de permisos",
                for (mode, label, help) in MODES {
                    button {
                        key: "{label}",
                        r#type: "button",
                        class: if mode == current { "sb-segment is-selected" } else { "sb-segment" },
                        aria_pressed: if mode == current { "true" } else { "false" },
                        title: help,
                        onclick: move |_| control.set(mode),
                        "{label}"
                    }
                }
            }
            span { class: "ch-time", "{help}" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_or_missing_modes_ask() {
        let mut saved: Saved = serde_json::from_str(r#"{"agent":"auto"}"#).unwrap();
        assert_eq!(*saved.slot(ModeSlot::Agent), PermissionMode::Auto);
        assert_eq!(*saved.slot(ModeSlot::Chat), PermissionMode::Ask);
        assert!(serde_json::from_str::<Saved>(r#"{"agent":"otro"}"#).is_err());
        assert_eq!(Saved::default().chat, PermissionMode::Ask);
    }
}
