/// Vista activa en el área principal de la aplicación.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ActiveView {
    Dashboard,
    Projects,
    Modules,
    Chat,
    /// Agente local sobre una carpeta (harness).
    Agent,
    /// Espacio de Kyō Web (id en `KyoCloud::open_space`).
    Space,
    Vault,
    Terminal,
    /// Consola de la VM Ubuntu Server local.
    Server,
}

/// Preferencia de tema configurada por el usuario (System = sigue a Windows 11)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ThemePreference {
    #[default]
    System,
    Dark,
    Light,
}

/// Preferencia de tema activa en la sesión
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppThemeMode(pub dioxus::prelude::Signal<ThemePreference>);

/// Estado global del tema visual resuelto (true = Dark, false = Light)
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppTheme(pub dioxus::prelude::Signal<bool>);

/// Control de visibilidad del modal de ajustes de Kyo
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IsSettingsOpen(pub dioxus::prelude::Signal<bool>);

/// Carpeta global de descargas compartida entre vistas y modales
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppDownloadsDir(pub dioxus::prelude::Signal<std::path::PathBuf>);

