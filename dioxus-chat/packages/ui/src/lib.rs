//! This crate contains all shared UI for the workspace.

mod hero;
pub use hero::Hero;

mod navbar;
pub use navbar::Navbar;

mod echo;
pub use echo::Echo;

pub mod chat;
pub use chat::*;

pub mod ai_providers;
pub mod chat_agent;
pub mod permission_mode;
pub mod chats;
pub use chats::{use_chats, ChatLink, Chats};

mod credential_card;
mod message_actions;
pub mod agent_view;
pub use agent_view::{AgentState, AgentView};

pub mod sidebar;
pub use sidebar::*;

pub mod models;
pub use models::*;

pub mod kyo_api;
pub mod markdown;
pub mod page_edit;
pub mod workspace_view;
pub use workspace_view::SpaceView;

pub mod dashboard;
pub use dashboard::*;

pub mod single_instance;
pub use single_instance::*;

mod child_job;

pub mod sidecar;
pub use sidecar::*;

pub mod settings;
pub use settings::*;

pub mod vault;
pub use vault::*;

pub mod voice;
pub use voice::*;

pub mod transfer_progress;
pub use transfer_progress::*;

pub mod music;
pub use music::*;

pub mod oauth;
pub use oauth::*;

pub mod kyo_cli;
pub use kyo_cli::*;

pub mod projects_view;
pub use projects_view::*;


pub mod dev_modules;
pub mod usage_view;
pub use dev_modules::*;

pub mod modules_view;
pub use modules_view::*;

pub mod brand_icons;
pub mod terminal_backend;

pub mod terminal;
pub use terminal::TerminalView;

/// Si el proceso se lanzó como helper elevado de la terminal, ejecuta el puente y devuelve su código.
pub fn run_terminal_helper_if_requested() -> Option<i32> {
    terminal_backend::run_helper_if_requested()
}

/// Cierra todas las sesiones de terminal abiertas (al salir de la app).
pub fn terminate_terminals() {
    terminal_backend::close_all_sessions();
}

/// Termina los comandos que el agente tenga en marcha (al salir de la app).
pub fn terminate_agent_commands() {
    kyo_harness::tools::kill_running_commands();
}

pub mod terminal_pty;
pub use terminal_pty::*;

pub mod vm_state;
pub use vm_state::*;

pub mod server_terminal;
pub use server_terminal::ServerTerminal;

