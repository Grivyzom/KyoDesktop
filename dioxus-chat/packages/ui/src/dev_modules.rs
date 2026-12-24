//! Catálogo e instalador de **módulos de desarrollo** para Kyo Desktop.
//!
//! Un "módulo" es una herramienta externa que ayuda a desarrollar software: lenguajes y
//! runtimes (Rust, Go, Node.js…), contenedores e infraestructura (Docker, kubectl…),
//! CLIs de frameworks (Angular, NestJS…) y apps de diseño/productividad (Figma, Notion…).
//!
//! - **Detección real** del sistema: comando de versión (`go version`, `docker --version`),
//!   paquetes de `winget export`, `npm ls -g`, `cargo install --list`, `brew list` o
//!   `/Applications/*.app`. El `PATH` se relee del registro en cada detección, así lo recién
//!   instalado aparece sin reiniciar Kyo.
//! - **Siempre la última versión**: "Instalar" nunca fija versión (winget/brew resuelven la más
//!   reciente, npm usa `@latest`, cargo la última publicada) y "Actualizar" ejecuta el upgrade.
//! - **Varias versiones**: las familias con paquetes por versión (Python 3.x, JDK, .NET SDK) se
//!   descubren en vivo con `winget search`, así aparecen versiones nuevas sin tocar Kyo, y se
//!   instalan lado a lado. Además se puede elegir una versión concreta (`--version`, `pkg@x`).
//! - **Módulos personalizados**: cualquier paquete de winget/brew; se guardan en
//!   `%APPDATA%/kyo/modules.json`.
//!
//! Ningún comando pasa por un shell con texto libre: los identificadores y versiones se validan
//! con [`is_safe_package_id`], [`is_safe_command_name`] y [`is_safe_version`].

use std::collections::HashMap;
use std::path::PathBuf;

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use serde::{Deserialize, Serialize};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Máximo de líneas conservadas en la consola de instalación.
const MAX_LOG_LINES: usize = 600;
/// Cuántas variantes (versiones mayores) mostrar por familia.
const MAX_FAMILY_VARIANTS: usize = 6;
/// Cuántas versiones concretas listar en el selector.
const MAX_LISTED_VERSIONS: usize = 40;

const WINGET_ERR_NO_UPGRADE: u32 = 0x8A15002B;

// ── Modelo ───────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModuleCategory {
    Runtime,
    Containers,
    Tooling,
    Framework,
    Design,
    Productivity,
}

impl ModuleCategory {
    pub const ALL: [ModuleCategory; 6] = [
        ModuleCategory::Runtime,
        ModuleCategory::Containers,
        ModuleCategory::Tooling,
        ModuleCategory::Framework,
        ModuleCategory::Design,
        ModuleCategory::Productivity,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ModuleCategory::Runtime => "Lenguajes y runtimes",
            ModuleCategory::Containers => "Contenedores e infraestructura",
            ModuleCategory::Tooling => "Herramientas de desarrollo",
            ModuleCategory::Framework => "Frameworks y CLIs",
            ModuleCategory::Design => "Diseño",
            ModuleCategory::Productivity => "Productividad y colaboración",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            ModuleCategory::Runtime => "Lenguajes",
            ModuleCategory::Containers => "Contenedores",
            ModuleCategory::Tooling => "Herramientas",
            ModuleCategory::Framework => "Frameworks",
            ModuleCategory::Design => "Diseño",
            ModuleCategory::Productivity => "Productividad",
        }
    }
}

/// Cómo se instala un módulo.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum InstallMethod {
    /// Gestor de paquetes del sistema: `winget` en Windows, `brew` en macOS.
    System {
        winget: Option<String>,
        brew: Option<String>,
        #[serde(default)]
        brew_cask: bool,
    },
    /// Paquete global de npm (requiere Node.js).
    Npm(String),
    /// Crate binario de `cargo install` (requiere Rust).
    Cargo(String),
}

/// Una versión mayor instalable como paquete propio (p. ej. `Python.Python.3.14`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModuleVariant {
    pub key: String,
    pub label: String,
    pub winget: Option<String>,
    pub brew: Option<String>,
    #[serde(default)]
    pub brew_cask: bool,
}

/// Familia de paquetes con una versión mayor en el id: `<prefijo><N><sufijo>`.
/// Se descubre en vivo con `winget search` para no quedar desactualizada.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VariantFamily {
    pub winget_prefix: String,
    #[serde(default)]
    pub winget_suffix: String,
    /// Plantilla de Homebrew con `{v}` (p. ej. `python@{v}`).
    #[serde(default)]
    pub brew_template: Option<String>,
    #[serde(default)]
    pub brew_cask: bool,
    /// Plantilla de etiqueta con `{v}` (p. ej. `Python {v}`).
    pub label_template: String,
    /// Versiones mayores conocidas, usadas si la búsqueda falla (más reciente primero).
    pub fallback: Vec<String>,
}

impl VariantFamily {
    fn variant(&self, key: &str) -> ModuleVariant {
        let shown = key.replace('_', ".");
        ModuleVariant {
            key: key.to_string(),
            label: self.label_template.replace("{v}", &shown),
            winget: Some(format!("{}{}{}", self.winget_prefix, key, self.winget_suffix)),
            brew: self.brew_template.as_ref().map(|t| t.replace("{v}", &shown)),
            brew_cask: self.brew_cask,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DevModule {
    pub id: String,
    pub name: String,
    pub category: ModuleCategory,
    pub description: String,
    pub homepage: String,
    pub method: InstallMethod,
    /// Ejecutable usado para detectar la versión (`<cmd> <args>`).
    #[serde(default)]
    pub detect_cmd: Option<String>,
    #[serde(default)]
    pub detect_args: Vec<String>,
    /// Id de otro módulo que debe estar instalado antes (p. ej. `node` para npm).
    #[serde(default)]
    pub requires: Option<String>,
    /// Nombre del bundle en `/Applications` (macOS) para apps de escritorio.
    #[serde(default)]
    pub mac_app: Option<String>,
    /// Slug del logo oficial (ver [`crate::brand_icons`]).
    #[serde(default)]
    pub icon: Option<String>,
    /// Color de marca para el monograma (si no hay logo).
    #[serde(default = "default_color")]
    pub color: String,
    /// Variantes fijas (p. ej. Node Current / LTS).
    #[serde(default)]
    pub variants: Vec<ModuleVariant>,
    /// Familia de variantes descubierta en vivo.
    #[serde(default)]
    pub family: Option<VariantFamily>,
    /// `true` si las variantes se reemplazan entre sí en lugar de convivir.
    #[serde(default)]
    pub exclusive_variants: bool,
    /// Consejo breve sobre versiones (p. ej. "Usa NVM para varias versiones").
    #[serde(default)]
    pub version_note: Option<String>,
    #[serde(default)]
    pub custom: bool,
}

fn default_color() -> String {
    "#6366f1".to_string()
}

impl DevModule {
    fn new(id: &str, name: &str, category: ModuleCategory, description: &str, homepage: &str, method: InstallMethod) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            category,
            description: description.into(),
            homepage: homepage.into(),
            method,
            detect_cmd: None,
            detect_args: Vec::new(),
            requires: None,
            mac_app: None,
            icon: None,
            color: default_color(),
            variants: Vec::new(),
            family: None,
            exclusive_variants: false,
            version_note: None,
            custom: false,
        }
    }

    fn sys(id: &str, name: &str, category: ModuleCategory, description: &str, homepage: &str) -> Self {
        Self::new(id, name, category, description, homepage, InstallMethod::System { winget: None, brew: None, brew_cask: false })
    }

    fn winget(mut self, id: &str) -> Self {
        if let InstallMethod::System { winget, .. } = &mut self.method {
            *winget = Some(id.into());
        }
        self
    }

    fn brew(mut self, name: &str) -> Self {
        if let InstallMethod::System { brew, .. } = &mut self.method {
            *brew = Some(name.into());
        }
        self
    }

    fn cask(mut self, name: &str) -> Self {
        if let InstallMethod::System { brew, brew_cask, .. } = &mut self.method {
            *brew = Some(name.into());
            *brew_cask = true;
        }
        self
    }

    fn detect(mut self, cmd: &str, args: &[&str]) -> Self {
        self.detect_cmd = Some(cmd.into());
        self.detect_args = args.iter().map(|s| s.to_string()).collect();
        self
    }

    fn app(mut self, bundle: &str) -> Self {
        self.mac_app = Some(bundle.into());
        self
    }

    fn icon(mut self, slug: &str) -> Self {
        self.icon = Some(slug.into());
        if let Some((_, hex)) = crate::brand_icons::brand_icon(slug) {
            self.color = hex.to_string();
        }
        self
    }

    fn color(mut self, hex: &str) -> Self {
        self.color = hex.into();
        self
    }

    fn requires(mut self, id: &str) -> Self {
        self.requires = Some(id.into());
        self
    }

    fn note(mut self, n: &str) -> Self {
        self.version_note = Some(n.into());
        self
    }

    fn family(mut self, f: VariantFamily) -> Self {
        self.family = Some(f);
        self
    }

    /// Monograma de 1–2 letras para el logo de la tarjeta cuando no hay icono de marca.
    pub fn monogram(&self) -> String {
        let words: Vec<&str> = self.name.split_whitespace().collect();
        let mut s = String::new();
        if words.len() >= 2 {
            for w in words.iter().take(2) {
                if let Some(c) = w.chars().find(|c| c.is_alphanumeric()) {
                    s.extend(c.to_uppercase());
                }
            }
        } else {
            let mut it = self.name.chars().filter(|c| c.is_alphanumeric());
            if let Some(c) = it.next() {
                s.extend(c.to_uppercase());
            }
            if let Some(c) = it.next() {
                s.extend(c.to_lowercase());
            }
        }
        s
    }

    /// Descripción corta del origen del paquete para la plataforma actual.
    pub fn source_label(&self) -> String {
        match &self.method {
            InstallMethod::System { winget, brew, brew_cask } => {
                if cfg!(windows) {
                    if let Some(f) = &self.family {
                        return format!("winget · {}*{}", f.winget_prefix, f.winget_suffix);
                    }
                    winget.as_ref().map(|w| format!("winget · {w}")).unwrap_or_else(|| "Instalación manual".into())
                } else if cfg!(target_os = "macos") {
                    brew.as_ref()
                        .map(|b| format!("brew{} · {b}", if *brew_cask { " --cask" } else { "" }))
                        .unwrap_or_else(|| "Instalación manual".into())
                } else {
                    "Instalación manual".into()
                }
            }
            InstallMethod::Npm(p) => format!("npm -g · {p}"),
            InstallMethod::Cargo(c) => format!("cargo install · {c}"),
        }
    }

    /// `true` si Kyo puede instalarlo automáticamente en este sistema operativo.
    pub fn can_auto_install(&self) -> bool {
        match &self.method {
            InstallMethod::System { winget, brew, .. } => {
                let fam = self.family.is_some() || !self.variants.is_empty();
                (cfg!(windows) && (winget.is_some() || fam)) || (cfg!(target_os = "macos") && (brew.is_some() || fam))
            }
            InstallMethod::Npm(_) | InstallMethod::Cargo(_) => true,
        }
    }

    /// `true` si se puede elegir una versión concreta (lista de versiones disponible).
    pub fn supports_version_pick(&self) -> bool {
        match &self.method {
            InstallMethod::System { .. } => cfg!(windows) && self.can_auto_install(),
            InstallMethod::Npm(_) | InstallMethod::Cargo(_) => true,
        }
    }

    pub fn has_variants(&self) -> bool {
        self.family.is_some() || !self.variants.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ModuleStatus {
    Unknown,
    Installed(Option<String>),
    NotInstalled,
}

impl ModuleStatus {
    pub fn is_installed(&self) -> bool {
        matches!(self, ModuleStatus::Installed(_))
    }
}

/// Estado detectado de una variante.
#[derive(Clone, Debug, PartialEq)]
pub struct VariantState {
    pub variant: ModuleVariant,
    /// Última versión publicada (según `winget search`), si se conoce.
    pub latest: Option<String>,
    /// `None` = no instalada; `Some(v)` = instalada (versión si se conoce).
    pub installed: Option<Option<String>>,
}

/// Operación en curso sobre un módulo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleOp {
    Install,
    Upgrade,
    Uninstall,
}

/// Qué instalar / actualizar / desinstalar.
#[derive(Clone, Debug, PartialEq)]
pub enum InstallTarget {
    /// El paquete principal (o la variante más reciente si el módulo tiene variantes).
    Latest,
    /// Una variante concreta (convive con las demás salvo `exclusive_variants`).
    Variant(ModuleVariant),
    /// Una versión exacta del paquete principal o de una variante.
    Version { variant: Option<ModuleVariant>, version: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModuleJob {
    pub module_id: String,
    pub label: String,
    pub op: ModuleOp,
    /// Clave de la variante afectada, si aplica.
    pub variant_key: Option<String>,
}

// ── Catálogo integrado ───────────────────────────────────────────────────────

fn npm(id: &str, name: &str, description: &str, homepage: &str, pkg: &str) -> DevModule {
    DevModule::new(id, name, ModuleCategory::Framework, description, homepage, InstallMethod::Npm(pkg.into())).requires("node")
}

fn cargo(id: &str, name: &str, description: &str, homepage: &str, krate: &str) -> DevModule {
    DevModule::new(id, name, ModuleCategory::Framework, description, homepage, InstallMethod::Cargo(krate.into())).requires("rust")
}

fn family(prefix: &str, suffix: &str, brew: Option<&str>, cask: bool, label: &str, fallback: &[&str]) -> VariantFamily {
    VariantFamily {
        winget_prefix: prefix.into(),
        winget_suffix: suffix.into(),
        brew_template: brew.map(Into::into),
        brew_cask: cask,
        label_template: label.into(),
        fallback: fallback.iter().map(|s| s.to_string()).collect(),
    }
}

/// Catálogo de módulos que Kyo ofrece de serie.
pub fn builtin_modules() -> Vec<DevModule> {
    use ModuleCategory::*;
    let mut node = DevModule::sys("node", "Node.js", Runtime, "Runtime de JavaScript con npm incluido. Instala la versión Current más reciente o la LTS.",
        "https://nodejs.org/")
        .winget("OpenJS.NodeJS").brew("node").detect("node", &["--version"]).icon("nodedotjs")
        .note("Current y LTS se reemplazan entre sí. Para tener varias versiones a la vez instala NVM.");
    node.variants = vec![
        ModuleVariant { key: "current".into(), label: "Current (más reciente)".into(), winget: Some("OpenJS.NodeJS".into()), brew: Some("node".into()), brew_cask: false },
        ModuleVariant { key: "lts".into(), label: "LTS (soporte extendido)".into(), winget: Some("OpenJS.NodeJS.LTS".into()), brew: None, brew_cask: false },
    ];
    node.exclusive_variants = true;

    vec![
        // Lenguajes y runtimes
        DevModule::sys("rust", "Rust", Runtime, "Toolchain de Rust vía rustup: rustc, cargo, clippy y rustfmt.",
            "https://www.rust-lang.org/tools/install")
            .winget("Rustlang.Rustup").brew("rustup").detect("rustc", &["--version"]).icon("rust")
            .note("rustup gestiona varias toolchains: `rustup toolchain install 1.80` o `rustup update`."),
        DevModule::sys("go", "Go", Runtime, "Lenguaje Go de Google: compilador, módulos y herramientas oficiales.",
            "https://go.dev/dl/")
            .winget("GoLang.Go").brew("go").detect("go", &["version"]).icon("go"),
        node,
        DevModule::sys("python", "Python", Runtime, "Intérprete de Python 3 con pip. Cada versión mayor se instala aparte y conviven entre sí.",
            "https://www.python.org/downloads/")
            .detect(if cfg!(windows) { "python" } else { "python3" }, &["--version"]).icon("python")
            .family(family("Python.Python.", "", Some("python@{v}"), false, "Python {v}", &["3.14", "3.13", "3.12", "3.11"]))
            .note("En Windows usa `py -3.13` para elegir la versión."),
        DevModule::sys("bun", "Bun", Runtime, "Runtime, bundler y gestor de paquetes de JavaScript todo en uno.",
            "https://bun.sh/")
            .winget("Oven-sh.Bun").brew("oven-sh/bun/bun").detect("bun", &["--version"]).icon("bun"),
        DevModule::sys("deno", "Deno", Runtime, "Runtime seguro para JavaScript y TypeScript.",
            "https://deno.com/")
            .winget("DenoLand.Deno").brew("deno").detect("deno", &["--version"]).icon("deno"),
        DevModule::sys("java", "Java JDK (Temurin)", Runtime, "Eclipse Temurin OpenJDK. Cada versión mayor se instala aparte y conviven entre sí.",
            "https://adoptium.net/")
            .detect("java", &["-version"]).icon("eclipseadoptium")
            .family(family("EclipseAdoptium.Temurin.", ".JDK", Some("temurin@{v}"), true, "JDK {v}", &["25", "21", "17"]))
            .note("JAVA_HOME apunta a la última instalada; cambia la versión activa ajustando JAVA_HOME."),
        DevModule::sys("dotnet", ".NET SDK", Runtime, "SDK de .NET para C#, F# y ASP.NET Core. Varios SDK conviven y se eligen con global.json.",
            "https://dotnet.microsoft.com/download")
            .detect("dotnet", &["--version"]).icon("dotnet")
            .family(family("Microsoft.DotNet.SDK.", "", None, false, ".NET SDK {v}", &["10", "9", "8"])),
        DevModule::sys("zig", "Zig", Runtime, "Lenguaje de sistemas y toolchain de C/C++ con compilación cruzada.",
            "https://ziglang.org/download/")
            .winget("zig.zig").brew("zig").detect("zig", &["version"]).icon("zig"),
        // Contenedores e infraestructura
        DevModule::sys("docker", "Docker Desktop", Containers, "Contenedores, Docker Compose y Kubernetes local.",
            "https://www.docker.com/products/docker-desktop/")
            .winget("Docker.DockerDesktop").cask("docker").detect("docker", &["--version"]).app("Docker.app").icon("docker"),
        DevModule::sys("podman", "Podman", Containers, "Motor de contenedores sin daemon, compatible con Docker.",
            "https://podman.io/")
            .winget("RedHat.Podman").brew("podman").detect("podman", &["--version"]).icon("podman"),
        DevModule::sys("kubectl", "kubectl", Containers, "CLI oficial para administrar clústeres de Kubernetes.",
            "https://kubernetes.io/docs/tasks/tools/")
            .winget("Kubernetes.kubectl").brew("kubernetes-cli").detect("kubectl", &["version", "--client"]).icon("kubernetes"),
        DevModule::sys("terraform", "Terraform", Containers, "Infraestructura como código de HashiCorp.",
            "https://developer.hashicorp.com/terraform/install")
            .winget("Hashicorp.Terraform").brew("hashicorp/tap/terraform").detect("terraform", &["--version"]).icon("terraform"),
        // Herramientas
        DevModule::sys("git", "Git", Tooling, "Control de versiones distribuido.",
            "https://git-scm.com/downloads")
            .winget("Git.Git").brew("git").detect("git", &["--version"]).icon("git"),
        DevModule::sys("gh", "GitHub CLI", Tooling, "GitHub desde la terminal: PRs, issues, Actions y releases.",
            "https://cli.github.com/")
            .winget("GitHub.cli").brew("gh").detect("gh", &["--version"]).icon("github"),
        DevModule::sys("nvm", "NVM", Tooling, "Gestor de versiones de Node.js: instala varias y cambia entre ellas (`nvm use`).",
            "https://github.com/coreybutler/nvm-windows")
            .winget("CoreyButler.NVMforWindows").brew("nvm").detect("nvm", &["version"]).icon("nvm"),
        DevModule::sys("vscode", "VS Code", Tooling, "Editor de código de Microsoft con extensiones.",
            "https://code.visualstudio.com/")
            .winget("Microsoft.VisualStudioCode").cask("visual-studio-code").detect("code", &["--version"])
            .app("Visual Studio Code.app").color("#007acc"),
        DevModule::sys("intellij", "IntelliJ IDEA CE", Tooling, "IDE de JetBrains para Java y Kotlin (Community Edition).",
            "https://www.jetbrains.com/idea/download/")
            .winget("JetBrains.IntelliJIDEA.Community").cask("intellij-idea-ce").app("IntelliJ IDEA CE.app").icon("intellijidea"),
        DevModule::sys("android-studio", "Android Studio", Tooling, "IDE oficial para apps Android con emuladores y SDK.",
            "https://developer.android.com/studio")
            .winget("Google.AndroidStudio").cask("android-studio").app("Android Studio.app").icon("androidstudio"),
        DevModule::sys("pnpm", "pnpm", Tooling, "Gestor de paquetes de Node rápido y eficiente en disco.",
            "https://pnpm.io/installation")
            .winget("pnpm.pnpm").brew("pnpm").detect("pnpm", &["--version"]).icon("pnpm"),
        DevModule::sys("postman", "Postman", Tooling, "Cliente para diseñar, probar y documentar APIs.",
            "https://www.postman.com/downloads/")
            .winget("Postman.Postman").cask("postman").app("Postman.app").icon("postman"),
        DevModule::sys("insomnia", "Insomnia", Tooling, "Cliente de APIs REST, GraphQL y gRPC de código abierto.",
            "https://insomnia.rest/download")
            .winget("Insomnia.Insomnia").cask("insomnia").app("Insomnia.app").icon("insomnia"),
        // Frameworks y CLIs
        npm("angular", "Angular CLI", "Crea, sirve y compila proyectos Angular (`ng`).",
            "https://angular.dev/tools/cli", "@angular/cli").icon("angular"),
        npm("nestjs", "NestJS CLI", "Andamiaje y generadores para backends NestJS (`nest`).",
            "https://docs.nestjs.com/cli/overview", "@nestjs/cli").icon("nestjs"),
        npm("vercel", "Vercel CLI", "Despliega y gestiona proyectos en Vercel desde la terminal.",
            "https://vercel.com/docs/cli", "vercel").icon("vercel"),
        npm("tauri-cli", "Tauri CLI", "Construye apps de escritorio con Tauri (`tauri`).",
            "https://tauri.app/", "@tauri-apps/cli").icon("tauri"),
        cargo("dioxus-cli", "Dioxus CLI", "Herramienta `dx` para apps Dioxus (web, escritorio y móvil). Compila desde fuente: puede tardar varios minutos.",
            "https://dioxuslabs.com/", "dioxus-cli").color("#e96020"),
        // Diseño
        DevModule::sys("figma", "Figma", Design, "Diseño de interfaces y prototipos colaborativos.",
            "https://www.figma.com/downloads/")
            .winget("Figma.Figma").cask("figma").app("Figma.app").icon("figma"),
        DevModule::sys("miro", "Miro", Design, "Pizarra colaborativa para diagramas, flujos y workshops.",
            "https://miro.com/apps/")
            .winget("Miro.Miro").cask("miro").app("Miro.app").icon("miro"),
        // Productividad
        DevModule::sys("notion", "Notion", Productivity, "Documentos, wikis y bases de datos del equipo.",
            "https://www.notion.com/desktop")
            .winget("Notion.Notion").cask("notion").app("Notion.app").icon("notion"),
        DevModule::sys("obsidian", "Obsidian", Productivity, "Notas en Markdown local con enlaces y grafos.",
            "https://obsidian.md/download")
            .winget("Obsidian.Obsidian").cask("obsidian").app("Obsidian.app").icon("obsidian"),
        DevModule::sys("slack", "Slack", Productivity, "Mensajería y canales para equipos.",
            "https://slack.com/downloads")
            .winget("SlackTechnologies.Slack").cask("slack").app("Slack.app").color("#e01e5a"),
        DevModule::sys("discord", "Discord", Productivity, "Voz, vídeo y chat para comunidades.",
            "https://discord.com/download")
            .winget("Discord.Discord").cask("discord").app("Discord.app").icon("discord"),
    ]
}

// ── Módulos personalizados (persistencia) ───────────────────────────────────

fn custom_modules_path() -> Option<PathBuf> {
    crate::settings::get_kyo_data_dir().map(|d| d.join("modules.json"))
}

pub fn load_custom_modules() -> Vec<DevModule> {
    let Some(path) = custom_modules_path() else { return Vec::new() };
    let Ok(raw) = std::fs::read_to_string(&path) else { return Vec::new() };
    let mut list: Vec<DevModule> = serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_default();
    // Revalidar todo lo leído del disco: el archivo podría haberse editado a mano.
    list.retain(|m| {
        let ids_ok = match &m.method {
            InstallMethod::System { winget, brew, .. } => {
                winget.as_deref().map(is_safe_package_id).unwrap_or(true)
                    && brew.as_deref().map(is_safe_package_id).unwrap_or(true)
            }
            InstallMethod::Npm(p) | InstallMethod::Cargo(p) => is_safe_package_id(p),
        };
        ids_ok && m.detect_cmd.as_deref().map(is_safe_command_name).unwrap_or(true)
    });
    for m in list.iter_mut() {
        m.custom = true;
        m.family = None;
        m.variants.clear();
        m.icon = m.icon.take().filter(|s| crate::brand_icons::brand_icon(s).is_some());
        m.detect_args.retain(|a| a.starts_with('-') && a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        if !m.homepage.starts_with("https://") {
            m.homepage.clear();
        }
    }
    list
}

pub fn save_custom_modules(list: &[DevModule]) -> Result<(), String> {
    let path = custom_modules_path().ok_or("No se encontró la carpeta de datos de Kyo")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// Identificadores de paquete aceptados: `Vendor.Product`, `@scope/pkg`, `tap/name/formula`, `python@3.12`.
pub fn is_safe_package_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 120
        && !s.starts_with('-')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+' | '@' | '/'))
}

/// Nombre de ejecutable simple, sin rutas ni metacaracteres de shell.
pub fn is_safe_command_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Versión concreta (`1.22.3`, `20.11.1`, `3.0.0-rc.1`).
pub fn is_safe_version(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && s.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false)
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

/// Construye un id estable a partir del nombre visible.
pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    format!("custom-{}", out.trim_matches('-'))
}

/// Compara versiones numéricamente (`3.15` > `3.9`, `10` > `9`); lo no numérico cuenta como 0.
pub fn cmp_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> Vec<u64> {
        s.split(|c: char| c == '.' || c == '_' || c == '-' || c == '+')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let (pa, pb) = (parse(a), parse(b));
    for i in 0..pa.len().max(pb.len()) {
        let o = pa.get(i).unwrap_or(&0).cmp(pb.get(i).unwrap_or(&0));
        if o != std::cmp::Ordering::Equal {
            return o;
        }
    }
    std::cmp::Ordering::Equal
}

// ── Entorno y ejecución de procesos ─────────────────────────────────────────

/// `PATH` actualizado: en Windows relee Machine + User del registro (lo recién instalado por
/// winget no aparece en el `PATH` heredado por el proceso de Kyo).
fn fresh_path() -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    #[cfg(windows)]
    {
        let script = "[Environment]::GetEnvironmentVariable('Path','Machine') + ';' + [Environment]::GetEnvironmentVariable('Path','User')";
        let mut cmd = std::process::Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        if let Ok(out) = cmd.output() {
            let fresh = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if out.status.success() && !fresh.is_empty() {
                return format!("{fresh};{current}");
            }
        }
        current
    }
    #[cfg(not(windows))]
    {
        // Las apps GUI de macOS heredan un PATH mínimo: añadir las rutas habituales de Homebrew/cargo.
        let home = std::env::var("HOME").unwrap_or_default();
        format!("/opt/homebrew/bin:/usr/local/bin:{home}/.cargo/bin:{current}")
    }
}

/// Crea un `Command` sin ventana. En Windows pasa por `cmd /C` para resolver `.cmd`/`.bat`
/// (npm, pnpm…). Todos los argumentos provienen del catálogo o están validados.
fn base_command(program: &str, args: &[String], path_env: &str) -> std::process::Command {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.arg("/D").arg("/C").arg(program).args(args);
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = std::process::Command::new(program);
        c.args(args);
        c
    };
    cmd.env("PATH", path_env).stdin(std::process::Stdio::null());
    cmd
}

fn sv(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// Ejecuta un comando y devuelve stdout (o stderr si stdout está vacío) si terminó con éxito.
fn run_capture(program: &str, args: &[String], path_env: &str) -> Option<String> {
    let out = base_command(program, args, path_env).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    if text.trim().is_empty() {
        // `java -version` escribe en stderr.
        text = String::from_utf8_lossy(&out.stderr).to_string();
    }
    Some(text)
}

/// Extrae algo con forma de versión (`1.82.0`, `v20.11.1`, `go1.22.3`) de la salida de un comando.
pub fn extract_version(text: &str) -> Option<String> {
    let first = text.lines().find(|l| !l.trim().is_empty())?;
    for raw in first.split(|c: char| c.is_whitespace() || c == ',' || c == '"' || c == '(' || c == ')') {
        let tok = raw.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        let tok = tok.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        if tok.contains('.') && tok.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
            return Some(tok.to_string());
        }
    }
    let trimmed = first.trim();
    if !trimmed.is_empty() && trimmed.len() <= 24 {
        Some(trimmed.to_string())
    } else {
        None
    }
}

/// Paquetes instalados según `winget export` → versión (ids en minúsculas).
#[cfg(windows)]
fn winget_installed(path_env: &str) -> Option<HashMap<String, String>> {
    let tmp = std::env::temp_dir().join(format!("kyo-winget-export-{}.json", std::process::id()));
    let args = vec![
        "export".to_string(),
        "-o".into(),
        tmp.to_string_lossy().to_string(),
        "--source".into(),
        "winget".into(),
        "--include-versions".into(),
        "--accept-source-agreements".into(),
        "--disable-interactivity".into(),
    ];
    // `winget export` puede salir con código ≠ 0 por paquetes sin origen; el archivo sigue siendo válido.
    let _ = base_command("winget", &args, path_env).output();
    let raw = std::fs::read_to_string(&tmp).ok()?;
    let _ = std::fs::remove_file(&tmp);
    let v: serde_json::Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let mut map = HashMap::new();
    for src in v.get("Sources")?.as_array()? {
        if let Some(pkgs) = src.get("Packages").and_then(|p| p.as_array()) {
            for p in pkgs {
                if let Some(id) = p.get("PackageIdentifier").and_then(|i| i.as_str()) {
                    let ver = p.get("Version").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    map.insert(id.to_lowercase(), ver);
                }
            }
        }
    }
    Some(map)
}

/// Fórmulas y casks instalados con Homebrew.
#[cfg(target_os = "macos")]
fn brew_installed(path_env: &str) -> std::collections::HashSet<String> {
    run_capture("brew", &sv(&["list", "-1"]), path_env)
        .map(|t| t.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

/// Busca en winget las versiones mayores de una familia: `(clave, última versión publicada)`.
fn discover_family(f: &VariantFamily, path_env: &str) -> Vec<(String, Option<String>)> {
    let mut found: Vec<(String, Option<String>)> = Vec::new();
    if cfg!(windows) {
        let args = vec![
            "search".to_string(),
            "--id".into(),
            f.winget_prefix.clone(),
            "--source".into(),
            "winget".into(),
            "--accept-source-agreements".into(),
            "--disable-interactivity".into(),
        ];
        if let Some(text) = run_capture("winget", &args, path_env) {
            found = parse_family_search(&text, f);
        }
    }
    if found.is_empty() {
        found = f.fallback.iter().map(|k| (k.clone(), None)).collect();
    }
    found.sort_by(|a, b| cmp_versions(&b.0, &a.0));
    found.truncate(MAX_FAMILY_VARIANTS);
    found
}

/// Extrae de la tabla de `winget search` los ids `<prefijo><N><sufijo>` y su versión.
pub fn parse_family_search(text: &str, f: &VariantFamily) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for line in text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        for (i, t) in toks.iter().enumerate() {
            let Some(rest) = t.strip_prefix(f.winget_prefix.as_str()) else { continue };
            let Some(key) = rest.strip_suffix(f.winget_suffix.as_str()) else { continue };
            let numeric = !key.is_empty()
                && key.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '_')
                && key.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false);
            if numeric && !out.iter().any(|(k, _)| k == key) {
                let ver = toks.get(i + 1).filter(|v| v.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false));
                out.push((key.to_string(), ver.map(|v| v.to_string())));
            }
        }
    }
    out
}

/// Paquetes globales de npm → versión.
fn npm_global_packages(path_env: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    // `npm ls` devuelve código 1 si hay dependencias con problemas: leer stdout igualmente.
    let Ok(out) = base_command("npm", &sv(&["ls", "-g", "--depth=0", "--json"]), path_env).output() else { return map };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else { return map };
    if let Some(deps) = v.get("dependencies").and_then(|d| d.as_object()) {
        for (name, info) in deps {
            let ver = info.get("version").and_then(|x| x.as_str()).unwrap_or("").to_string();
            map.insert(name.clone(), ver);
        }
    }
    map
}

/// Crates instalados con `cargo install` → versión.
fn cargo_installed_crates(path_env: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(text) = run_capture("cargo", &sv(&["install", "--list"]), path_env) else { return map };
    for line in text.lines() {
        if line.starts_with(char::is_whitespace) || !line.ends_with(':') {
            continue;
        }
        let mut parts = line.trim_end_matches(':').split_whitespace();
        if let (Some(name), Some(ver)) = (parts.next(), parts.next()) {
            map.insert(name.to_string(), ver.trim_start_matches('v').to_string());
        }
    }
    map
}

/// Información del gestor de paquetes del sistema.
#[derive(Clone, Debug, PartialEq)]
pub struct PackageManagerInfo {
    pub name: &'static str,
    pub version: Option<String>,
}

/// Resultado de una detección completa.
#[derive(Clone, Debug, Default)]
pub struct DetectReport {
    pub statuses: HashMap<String, ModuleStatus>,
    pub variants: HashMap<String, Vec<VariantState>>,
    pub package_manager: Option<PackageManagerInfo>,
}

/// Detecta el estado de todos los módulos (bloqueante: ejecutar en `spawn_blocking`).
pub fn detect_all(modules: &[DevModule]) -> DetectReport {
    let path_env = fresh_path();
    let pm_name = if cfg!(windows) { "winget" } else if cfg!(target_os = "macos") { "brew" } else { "" };
    let needs_npm = modules.iter().any(|m| matches!(m.method, InstallMethod::Npm(_)));
    let needs_cargo = modules.iter().any(|m| matches!(m.method, InstallMethod::Cargo(_)));

    // Todo en paralelo: `winget export`, `winget search` y `npm ls -g` tardan ~2-3 s cada uno.
    let (pm, sys_installed, npm_pkgs, cargo_pkgs, by_cmd, families) = std::thread::scope(|sc| {
        let path = path_env.as_str();
        let pm_h = sc.spawn(move || {
            if pm_name.is_empty() {
                return None;
            }
            run_capture(pm_name, &sv(&["--version"]), path)
                .map(|t| PackageManagerInfo { name: pm_name, version: extract_version(&t) })
        });
        // Paquetes del sistema instalados → versión (en macOS solo nombres).
        let sys_h = sc.spawn(move || -> Option<HashMap<String, String>> {
            #[cfg(windows)]
            {
                winget_installed(path)
            }
            #[cfg(target_os = "macos")]
            {
                Some(brew_installed(path).into_iter().map(|n| (n.to_lowercase(), String::new())).collect())
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                let _ = path;
                None
            }
        });
        let npm_h = sc.spawn(move || if needs_npm { npm_global_packages(path) } else { HashMap::new() });
        let cargo_h = sc.spawn(move || if needs_cargo { cargo_installed_crates(path) } else { HashMap::new() });
        let fam_handles: Vec<_> = modules
            .iter()
            .filter_map(|m| {
                let f = m.family.clone()?;
                let id = m.id.clone();
                Some(sc.spawn(move || (id, discover_family(&f, path))))
            })
            .collect();
        let cmd_handles: Vec<_> = modules
            .iter()
            .filter(|m| matches!(m.method, InstallMethod::System { .. }))
            .filter_map(|m| {
                let c = m.detect_cmd.clone()?;
                let args = m.detect_args.clone();
                let id = m.id.clone();
                Some(sc.spawn(move || (id, run_capture(&c, &args, path).map(|t| extract_version(&t)))))
            })
            .collect();
        let by_cmd: HashMap<String, Option<String>> = cmd_handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .filter_map(|(id, r)| r.map(|v| (id, v)))
            .collect();
        let families: HashMap<String, Vec<(String, Option<String>)>> =
            fam_handles.into_iter().filter_map(|h| h.join().ok()).collect();
        (
            pm_h.join().ok().flatten(),
            sys_h.join().ok().flatten(),
            npm_h.join().unwrap_or_default(),
            cargo_h.join().unwrap_or_default(),
            by_cmd,
            families,
        )
    });

    // Paquete del sistema instalado → Some(versión)
    let sys_lookup = |winget: Option<&String>, brew: Option<&String>| -> Option<Option<String>> {
        let map = sys_installed.as_ref()?;
        let key = if cfg!(windows) { winget } else { brew }?;
        // brew list muestra solo el último segmento de `tap/name/formula`.
        let key = key.rsplit('/').next().unwrap_or(key).to_lowercase();
        map.get(&key).map(|v| Some(v.clone()).filter(|s| !s.is_empty()))
    };

    let mut report = DetectReport { package_manager: pm, ..Default::default() };
    for m in modules {
        // Variantes resueltas
        let mut variants: Vec<VariantState> = Vec::new();
        if let Some(f) = &m.family {
            for (key, latest) in families.get(&m.id).cloned().unwrap_or_default() {
                let variant = f.variant(&key);
                let mut installed = sys_lookup(variant.winget.as_ref(), variant.brew.as_ref());
                // Instalada fuera de winget (instalador oficial, Visual Studio…): la versión activa
                // detectada por comando revela al menos su versión mayor.
                if installed.is_none() {
                    let shown = key.replace('_', ".");
                    if let Some(Some(v)) = by_cmd.get(&m.id) {
                        if v == &shown || v.starts_with(&format!("{shown}.")) {
                            installed = Some(Some(v.clone()));
                        }
                    }
                }
                variants.push(VariantState { variant, latest, installed });
            }
        }
        for v in &m.variants {
            let installed = sys_lookup(v.winget.as_ref(), v.brew.as_ref());
            variants.push(VariantState { variant: v.clone(), latest: None, installed });
        }

        let status = match &m.method {
            InstallMethod::Npm(p) => match npm_pkgs.get(p) {
                Some(v) => ModuleStatus::Installed(Some(v.clone()).filter(|s| !s.is_empty())),
                None => ModuleStatus::NotInstalled,
            },
            InstallMethod::Cargo(c) => match cargo_pkgs.get(c) {
                Some(v) => ModuleStatus::Installed(Some(v.clone())),
                None => ModuleStatus::NotInstalled,
            },
            InstallMethod::System { winget, brew, .. } => {
                if let Some(ver) = by_cmd.get(&m.id) {
                    ModuleStatus::Installed(ver.clone())
                } else if let Some(v) = variants.iter().find_map(|v| v.installed.clone()) {
                    ModuleStatus::Installed(v)
                } else if let Some(v) = sys_lookup(winget.as_ref(), brew.as_ref()) {
                    ModuleStatus::Installed(v)
                } else if cfg!(target_os = "macos")
                    && m.mac_app.as_ref().map(|app| {
                        std::path::Path::new("/Applications").join(app).exists()
                            || std::env::var("HOME")
                                .map(|h| std::path::Path::new(&h).join("Applications").join(app).exists())
                                .unwrap_or(false)
                    }).unwrap_or(false)
                {
                    ModuleStatus::Installed(None)
                } else {
                    ModuleStatus::NotInstalled
                }
            }
        };
        report.statuses.insert(m.id.clone(), status);
        if !variants.is_empty() {
            report.variants.insert(m.id.clone(), variants);
        }
    }
    report
}

/// Programa y argumentos para una operación. Con `variant` se actúa sobre ese paquete.
pub fn job_command(m: &DevModule, op: ModuleOp, variant: Option<&ModuleVariant>, version: Option<&str>) -> Result<(String, Vec<String>), String> {
    if let Some(v) = version {
        if !is_safe_version(v) {
            return Err(format!("Versión no válida: {v}"));
        }
    }
    let (winget, brew, brew_cask) = match (&m.method, variant) {
        (_, Some(v)) => (v.winget.clone(), v.brew.clone(), v.brew_cask),
        (InstallMethod::System { winget, brew, brew_cask }, None) => (winget.clone(), brew.clone(), *brew_cask),
        _ => (None, None, false),
    };
    match &m.method {
        InstallMethod::System { .. } if cfg!(windows) => {
            let id = winget.ok_or_else(|| format!("{} no tiene paquete de winget.", m.name))?;
            let verb = match op {
                ModuleOp::Install => "install",
                ModuleOp::Upgrade => "upgrade",
                ModuleOp::Uninstall => "uninstall",
            };
            let mut args = sv(&[verb, "--id", &id, "-e", "--source", "winget", "--silent", "--accept-source-agreements", "--disable-interactivity"]);
            if op != ModuleOp::Uninstall {
                args.push("--accept-package-agreements".into());
            }
            if let (Some(v), ModuleOp::Install) = (version, op) {
                // `--force` permite cambiar a otra versión aunque ya haya una instalada.
                args.extend(sv(&["--version", v, "--force"]));
            }
            Ok(("winget".into(), args))
        }
        InstallMethod::System { .. } if cfg!(target_os = "macos") => {
            let name = brew.ok_or_else(|| format!("{} no tiene fórmula de Homebrew.", m.name))?;
            if version.is_some() {
                return Err("Homebrew no permite fijar versiones concretas; elige una variante.".into());
            }
            let verb = match op {
                ModuleOp::Install => "install",
                ModuleOp::Upgrade => "upgrade",
                ModuleOp::Uninstall => "uninstall",
            };
            let mut args = sv(&[verb]);
            if brew_cask {
                args.push("--cask".into());
            }
            args.push(name);
            Ok(("brew".into(), args))
        }
        InstallMethod::System { .. } => Err(format!(
            "{} no se puede instalar automáticamente en este sistema. Usa el sitio oficial.",
            m.name
        )),
        InstallMethod::Npm(p) => match op {
            ModuleOp::Install | ModuleOp::Upgrade => {
                let spec = format!("{p}@{}", version.unwrap_or("latest"));
                Ok(("npm".into(), vec!["install".into(), "-g".into(), spec]))
            }
            ModuleOp::Uninstall => Ok(("npm".into(), sv(&["uninstall", "-g", p]))),
        },
        InstallMethod::Cargo(c) => match op {
            ModuleOp::Install | ModuleOp::Upgrade => {
                let mut args = sv(&["install", c, "--locked"]);
                if let Some(v) = version {
                    args.extend(sv(&["--version", v, "--force"]));
                }
                Ok(("cargo".into(), args))
            }
            ModuleOp::Uninstall => Ok(("cargo".into(), sv(&["uninstall", c]))),
        },
    }
}

/// Parsea `winget show --versions`: las líneas tras la fila de guiones.
pub fn parse_winget_versions(text: &str) -> Vec<String> {
    let mut after = false;
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if !after {
            after = t.len() >= 3 && t.chars().all(|c| c == '-');
            continue;
        }
        if let Some(v) = t.split_whitespace().next() {
            if is_safe_version(v) {
                out.push(v.to_string());
            }
        }
    }
    out
}

/// Lista las versiones publicadas (más recientes primero, sin prereleases).
pub async fn list_versions(m: DevModule, variant: Option<ModuleVariant>) -> Result<Vec<String>, String> {
    let mut versions: Vec<String> = match &m.method {
        InstallMethod::Cargo(c) => {
            let url = format!("https://crates.io/api/v1/crates/{c}/versions");
            let resp = reqwest::Client::new()
                .get(&url)
                .header("User-Agent", "kyo-desktop (module installer)")
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let v: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
            v.get("versions")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter(|e| !e.get("yanked").and_then(|y| y.as_bool()).unwrap_or(false))
                        .filter_map(|e| e.get("num").and_then(|n| n.as_str()).map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        }
        _ => {
            let m2 = m.clone();
            tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
                let path = fresh_path();
                match &m2.method {
                    InstallMethod::Npm(p) => {
                        let out = base_command("npm", &sv(&["view", p, "versions", "--json"]), &path)
                            .output()
                            .map_err(|e| e.to_string())?;
                        let v: Vec<String> = serde_json::from_slice(&out.stdout).map_err(|_| "npm no devolvió versiones".to_string())?;
                        Ok(v)
                    }
                    InstallMethod::System { winget, .. } if cfg!(windows) => {
                        let id = variant.as_ref().and_then(|v| v.winget.clone()).or_else(|| winget.clone())
                            .ok_or("Sin paquete de winget")?;
                        let args = sv(&["show", "--id", &id, "-e", "--versions", "--source", "winget", "--accept-source-agreements", "--disable-interactivity"]);
                        let text = run_capture("winget", &args, &path).ok_or("winget no pudo listar versiones")?;
                        Ok(parse_winget_versions(&text))
                    }
                    _ => Err("Este gestor no permite elegir versión.".into()),
                }
            })
            .await
            .map_err(|e| e.to_string())??
        }
    };
    versions.retain(|v| is_safe_version(v) && !v.contains('-'));
    versions.sort_by(|a, b| cmp_versions(b, a));
    versions.dedup();
    versions.truncate(MAX_LISTED_VERSIONS);
    Ok(versions)
}

/// Descripción legible de los códigos de salida más comunes de winget.
fn describe_exit(program: &str, code: Option<i32>) -> String {
    match code {
        Some(0) => "Completado".into(),
        Some(c) if program == "winget" => {
            let hex = format!("0x{:08X}", c as u32);
            let hint = match c as u32 {
                WINGET_ERR_NO_UPGRADE => "ya está instalado y no hay actualización disponible",
                0x8A150014 => "no se encontró el paquete en el origen winget",
                0x8A150011 => "hash del instalador no coincide",
                0x8A150010 => "no hay instalador aplicable para este sistema",
                0x8A150056 => "la instalación fue cancelada (UAC rechazado o cerrada)",
                0x8A150101 => "el instalador está en uso por otra instalación; reintenta",
                0x8A150109 => "se requiere reiniciar el equipo para completar",
                0x8A150061 => "el paquete ya está instalado (usa Actualizar)",
                _ => "consulta el registro para más detalles",
            };
            format!("winget terminó con {hex}: {hint}")
        }
        Some(c) => format!("{program} terminó con código {c}"),
        None => format!("{program} fue interrumpido"),
    }
}

// ── Estado global (contexto) ────────────────────────────────────────────────

/// Estado compartido de módulos. Vive en el `App` para que una instalación continúe aunque el
/// usuario cambie de vista.
#[derive(Clone, Copy, PartialEq)]
pub struct DevModulesState {
    pub modules: Signal<Vec<DevModule>>,
    pub statuses: Signal<HashMap<String, ModuleStatus>>,
    pub variants: Signal<HashMap<String, Vec<VariantState>>>,
    pub package_manager: Signal<Option<Option<PackageManagerInfo>>>,
    pub detecting: Signal<bool>,
    pub job: Signal<Option<ModuleJob>>,
    pub log: Signal<Vec<String>>,
    /// Resultado de la última operación: (éxito, mensaje).
    pub last_result: Signal<Option<(bool, String)>>,
}

impl DevModulesState {
    pub fn new() -> Self {
        let mut modules = builtin_modules();
        modules.extend(load_custom_modules());
        Self {
            modules: Signal::new(modules),
            statuses: Signal::new(HashMap::new()),
            variants: Signal::new(HashMap::new()),
            package_manager: Signal::new(None),
            detecting: Signal::new(false),
            job: Signal::new(None),
            log: Signal::new(Vec::new()),
            last_result: Signal::new(None),
        }
    }

    pub fn installed_count(&self) -> usize {
        self.statuses.read().values().filter(|s| s.is_installed()).count()
    }

    /// Vuelve a detectar todos los módulos en segundo plano.
    pub fn refresh(&self) {
        let mut detecting = self.detecting;
        if *detecting.peek() {
            return;
        }
        detecting.set(true);
        let modules = self.modules.peek().clone();
        let mut statuses = self.statuses;
        let mut variants = self.variants;
        let mut pm_sig = self.package_manager;
        spawn_forever(async move {
            if let Ok(report) = tokio::task::spawn_blocking(move || detect_all(&modules)).await {
                statuses.set(report.statuses);
                variants.set(report.variants);
                pm_sig.set(Some(report.package_manager));
            }
            detecting.set(false);
        });
    }

    fn push_log(mut log: Signal<Vec<String>>, line: String) {
        let mut l = log.write();
        l.push(line);
        let len = l.len();
        if len > MAX_LOG_LINES {
            l.drain(0..len - MAX_LOG_LINES);
        }
    }

    /// Variante más reciente conocida de un módulo con variantes.
    pub fn latest_variant(&self, module_id: &str) -> Option<ModuleVariant> {
        self.variants.peek().get(module_id).and_then(|v| v.first()).map(|v| v.variant.clone())
    }

    /// Lanza una operación sobre un módulo, transmitiendo la salida a `log`.
    pub fn run_job(&self, module: DevModule, op: ModuleOp, target: InstallTarget) {
        let mut job = self.job;
        if job.peek().is_some() {
            return;
        }
        let mut last_result = self.last_result;
        // "Última" en un módulo con variantes = la variante más reciente descubierta.
        let (variant, version) = match target {
            InstallTarget::Latest if module.has_variants() && op == ModuleOp::Install => {
                match self.latest_variant(&module.id) {
                    Some(v) => (Some(v), None),
                    None => {
                        last_result.set(Some((false, format!("Aún no se conocen las versiones de {}. Pulsa Detectar.", module.name))));
                        return;
                    }
                }
            }
            InstallTarget::Latest => (None, None),
            InstallTarget::Variant(v) => (Some(v), None),
            InstallTarget::Version { variant, version } => (variant, Some(version)),
        };
        let (program, args) = match job_command(&module, op, variant.as_ref(), version.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                last_result.set(Some((false, e)));
                return;
            }
        };
        let label = {
            let base = variant.as_ref().map(|v| format!("{} · {}", module.name, v.label)).unwrap_or_else(|| module.name.clone());
            match &version {
                Some(v) => format!("{base} {v}"),
                None => base,
            }
        };
        let mut log = self.log;
        let this = *self;
        log.set(vec![format!("$ {program} {}", args.join(" "))]);
        last_result.set(None);
        job.set(Some(ModuleJob {
            module_id: module.id.clone(),
            label: label.clone(),
            op,
            variant_key: variant.as_ref().map(|v| v.key.clone()),
        }));

        spawn_forever(async move {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let prog = program.clone();
            let worker = tokio::task::spawn_blocking(move || run_streaming(&prog, &args, tx));
            while let Some(line) = rx.recv().await {
                Self::push_log(log, line);
            }
            let outcome = worker.await.unwrap_or_else(|e| Err(e.to_string()));
            let verb = match op {
                ModuleOp::Install => "instalado",
                ModuleOp::Upgrade => "actualizado",
                ModuleOp::Uninstall => "desinstalado",
            };
            let msg = match outcome {
                Ok(Some(0)) => (true, format!("{label} {verb} correctamente.")),
                Ok(Some(c)) if op == ModuleOp::Upgrade && program == "winget" && c as u32 == WINGET_ERR_NO_UPGRADE => {
                    (true, format!("{label} ya está en la última versión."))
                }
                Ok(code) => (false, format!("{label}: {}", describe_exit(&program, code))),
                Err(e) => (false, format!("No se pudo ejecutar {program}: {e}")),
            };
            Self::push_log(log, format!("— {}", msg.1));
            last_result.set(Some(msg));
            job.set(None);
            this.refresh();
        });
    }

    pub fn add_custom(&self, m: DevModule) -> Result<(), String> {
        let mut modules = self.modules;
        if modules.peek().iter().any(|x| x.id == m.id) {
            return Err("Ya existe un módulo con ese nombre.".into());
        }
        let mut customs: Vec<DevModule> = modules.peek().iter().filter(|x| x.custom).cloned().collect();
        customs.push(m.clone());
        save_custom_modules(&customs)?;
        modules.write().push(m);
        self.refresh();
        Ok(())
    }

    pub fn remove_custom(&self, id: &str) -> Result<(), String> {
        let mut modules = self.modules;
        let customs: Vec<DevModule> = modules.peek().iter().filter(|x| x.custom && x.id != id).cloned().collect();
        save_custom_modules(&customs)?;
        modules.write().retain(|x| !(x.custom && x.id == id));
        Ok(())
    }
}

impl Default for DevModulesState {
    fn default() -> Self {
        Self::new()
    }
}

/// Obtiene el contexto de módulos; si la app no lo provee, crea uno local.
pub fn use_dev_modules() -> DevModulesState {
    match try_use_context::<DevModulesState>() {
        Some(s) => s,
        None => use_hook(DevModulesState::new),
    }
}

/// Ejecuta un proceso enviando cada línea de stdout/stderr por `tx`. Devuelve el código de salida.
fn run_streaming(
    program: &str,
    args: &[String],
    tx: tokio::sync::mpsc::UnboundedSender<String>,
) -> Result<Option<i32>, String> {
    use std::io::Read;
    use std::process::Stdio;

    let path_env = fresh_path();
    let mut cmd = base_command(program, args, &path_env);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;

    let pump = |mut reader: Box<dyn Read + Send>, tx: tokio::sync::mpsc::UnboundedSender<String>| {
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut pending: Vec<u8> = Vec::new();
            let mut last_sent = String::new();
            let flush = |bytes: &[u8], last_sent: &mut String| {
                let line = String::from_utf8_lossy(bytes).trim().to_string();
                // Filtrar los spinners y barras de progreso de winget (`-\|/`, `█▒`).
                let meaningful = line.chars().any(|c| c.is_alphanumeric())
                    && !line.chars().all(|c| matches!(c, '█' | '▒' | ' ' | '-' | '\\' | '|' | '/'));
                if meaningful && line != *last_sent {
                    let _ = tx.send(line.clone());
                    *last_sent = line;
                }
            };
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        for &b in &buf[..n] {
                            if b == b'\n' || b == b'\r' {
                                flush(&pending, &mut last_sent);
                                pending.clear();
                            } else {
                                pending.push(b);
                            }
                        }
                    }
                }
            }
            if !pending.is_empty() {
                flush(&pending, &mut last_sent);
            }
        })
    };

    let out = child.stdout.take().map(|s| pump(Box::new(s), tx.clone()));
    let err = child.stderr.take().map(|s| pump(Box::new(s), tx.clone()));
    let status = child.wait().map_err(|e| e.to_string())?;
    if let Some(h) = out {
        let _ = h.join();
    }
    if let Some(h) = err {
        let _ = h.join();
    }
    Ok(status.code())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn version_extraction() {
        assert_eq!(extract_version("rustc 1.82.0 (f6e511eec 2024-10-15)").as_deref(), Some("1.82.0"));
        assert_eq!(extract_version("go version go1.22.3 windows/amd64").as_deref(), Some("1.22.3"));
        assert_eq!(extract_version("v20.11.1\n").as_deref(), Some("20.11.1"));
        assert_eq!(extract_version("Docker version 27.1.1, build 6312585").as_deref(), Some("27.1.1"));
        assert_eq!(extract_version("openjdk version \"21.0.4\" 2024-07-16").as_deref(), Some("21.0.4"));
    }

    #[test]
    fn package_id_validation() {
        assert!(is_safe_package_id("Figma.Figma"));
        assert!(is_safe_package_id("@angular/cli"));
        assert!(is_safe_package_id("python@3.12"));
        assert!(!is_safe_package_id("foo & calc"));
        assert!(!is_safe_package_id("--force"));
        assert!(!is_safe_package_id("a|b"));
        assert!(is_safe_command_name("docker"));
        assert!(!is_safe_command_name("..\\evil.exe x"));
        assert!(is_safe_version("1.22.3"));
        assert!(!is_safe_version("1.0 & calc"));
        assert!(!is_safe_version("--force"));
    }

    #[test]
    fn version_ordering() {
        use std::cmp::Ordering::*;
        assert_eq!(cmp_versions("3.15", "3.9"), Greater);
        assert_eq!(cmp_versions("10", "9"), Greater);
        assert_eq!(cmp_versions("3_1", "3"), Greater);
        assert_eq!(cmp_versions("1.2.0", "1.2"), Equal);
    }

    #[test]
    fn family_search_parsing() {
        let py = family("Python.Python.", "", None, false, "Python {v}", &[]);
        let text = "Nombre      Id                 Versión\n------\nPython 3.13 Python.Python.3.13 3.13.17\nPython 3.15 Python.Python.3.15 3.15.3\n";
        let got = parse_family_search(text, &py);
        assert_eq!(got, vec![("3.13".into(), Some("3.13.17".into())), ("3.15".into(), Some("3.15.3".into()))]);

        let jdk = family("EclipseAdoptium.Temurin.", ".JDK", None, false, "JDK {v}", &[]);
        let text = "Eclipse Temurin JDK with Hotspot 21  EclipseAdoptium.Temurin.21.JDK  21.0.13.102\nX EclipseAdoptium.Temurin.21.JRE 21.0.1";
        assert_eq!(parse_family_search(text, &jdk), vec![("21".into(), Some("21.0.13.102".into()))]);

        let net = family("Microsoft.DotNet.SDK.", "", None, false, ".NET SDK {v}", &[]);
        let text = "a Microsoft.DotNet.SDK.Preview 11.0.100-rc\nb Microsoft.DotNet.SDK.3_1 3.1.426";
        assert_eq!(parse_family_search(text, &net), vec![("3_1".into(), Some("3.1.426".into()))]);
        assert_eq!(net.variant("3_1").label, ".NET SDK 3.1");
    }

    #[test]
    fn winget_versions_parsing() {
        let text = "Encontrado Go [GoLang.Go]\nVersión\n-------\n1.27.5\n1.27.4\n";
        assert_eq!(parse_winget_versions(text), vec!["1.27.5", "1.27.4"]);
    }

    #[test]
    fn commands_prefer_latest() {
        let mods = builtin_modules();
        let angular = mods.iter().find(|m| m.id == "angular").unwrap();
        let (_, args) = job_command(angular, ModuleOp::Install, None, None).unwrap();
        assert_eq!(args.last().unwrap(), "@angular/cli@latest");
        let (_, args) = job_command(angular, ModuleOp::Install, None, Some("19.2.0")).unwrap();
        assert_eq!(args.last().unwrap(), "@angular/cli@19.2.0");
        assert!(job_command(angular, ModuleOp::Install, None, Some("1 & calc")).is_err());
        if cfg!(windows) {
            let go = mods.iter().find(|m| m.id == "go").unwrap();
            let (p, args) = job_command(go, ModuleOp::Install, None, None).unwrap();
            assert_eq!(p, "winget");
            assert!(!args.contains(&"--version".to_string()));
            let (_, args) = job_command(go, ModuleOp::Upgrade, None, None).unwrap();
            assert_eq!(args[0], "upgrade");
        }
    }

    /// Detección real en la máquina actual: `cargo test -p ui detect_smoke -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn detect_smoke() {
        let mods = builtin_modules();
        let t = std::time::Instant::now();
        let r = detect_all(&mods);
        println!("gestor: {:?} ({:?})", r.package_manager, t.elapsed());
        for m in &mods {
            println!("{:<14} {:?}", m.id, r.statuses.get(&m.id));
            for v in r.variants.get(&m.id).into_iter().flatten() {
                println!("    {:<22} latest={:?} installed={:?}", v.variant.label, v.latest, v.installed);
            }
        }
    }

    #[test]
    fn catalog_is_consistent() {
        let mods = builtin_modules();
        let ids: HashSet<_> = mods.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids.len(), mods.len(), "ids duplicados");
        for m in &mods {
            if let Some(r) = &m.requires {
                assert!(ids.contains(r.as_str()), "{} requiere {r} inexistente", m.id);
            }
            if let Some(i) = &m.icon {
                assert!(crate::brand_icons::brand_icon(i).is_some(), "icono {i} inexistente");
            }
        }
    }
}
