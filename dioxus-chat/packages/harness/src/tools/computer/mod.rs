//! Manejo de los programas del equipo con ratón y teclado. El modelo recibe cada ventana como una lista de
//! controles numerados (la misma información que usan los lectores de pantalla), así que no necesita visión.
//! El permiso es por programa.

mod desktop;

use super::{consequential, parse, text, Tool, ToolContext, ToolOutput, ToolSpec};
use crate::permission::Risk;
use async_trait::async_trait;
use desktop::{Button, Combo, Desktop, Window};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub fn computer_tools() -> Vec<Arc<dyn Tool>> {
    let state = Arc::new(State::default());
    [Action::Windows, Action::Read, Action::Click, Action::Type, Action::Key, Action::Scroll]
        .into_iter()
        .map(|action| Arc::new(ComputerTool { action, state: state.clone() }) as Arc<dyn Tool>)
        .collect()
}

#[derive(Default)]
struct State {
    desktop: OnceLock<Desktop>,
    /// Ventana de la última lectura y nombre de sus controles; con ello se pide permiso.
    seen: Mutex<Option<(Window, Vec<String>)>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Windows,
    Read,
    Click,
    Type,
    Key,
    Scroll,
}

struct ComputerTool {
    action: Action,
    state: Arc<State>,
}

#[derive(Deserialize)]
struct ClickInput {
    r#ref: usize,
    #[serde(default)]
    button: String,
}
#[derive(Deserialize)]
struct TypeInput {
    r#ref: Option<usize>,
    text: String,
}
#[derive(Deserialize)]
struct KeyInput {
    keys: String,
}
#[derive(Deserialize)]
struct ScrollInput {
    r#ref: Option<usize>,
    direction: String,
}

/// Programas que no se manejan así, con el motivo.
fn check_allowed(window: &Window) -> Result<(), String> {
    const TERMINALS: [&str; 12] = [
        "windowsterminal", "openconsole", "conhost", "cmd", "powershell", "powershell_ise", "pwsh", "wsl", "mintty",
        "wezterm-gui", "alacritty", "regedit",
    ];
    const BROWSERS: [&str; 6] = ["chrome", "msedge", "brave", "vivaldi", "opera", "chromium"];
    const SECRETS: [&str; 12] = [
        "consent", "credentialuibroker", "logonui", "lockapp", "sechealthui", "securityhealthsystray", "1password",
        "bitwarden", "keepass", "keepassxc", "dashlane", "enpass",
    ];
    let app = window.app.as_str();
    // Podría aprobarse sus propios permisos.
    if window.pid == std::process::id() || app.starts_with("kyo") {
        return Err("Kyo no puede manejar su propia ventana".into());
    }
    if TERMINALS.contains(&app) {
        return Err("Las consolas y el registro no se manejan así: usa run_command, que muestra al usuario cada comando".into());
    }
    if BROWSERS.contains(&app) {
        return Err("Para el navegador usa browser_open y las demás herramientas browser_".into());
    }
    if SECRETS.contains(&app) {
        return Err("Esa ventana trata con contraseñas o con la seguridad del equipo: debe usarla el usuario".into());
    }
    Ok(())
}

impl ComputerTool {
    fn window(&self, input: &Value) -> Option<Window> {
        match self.action {
            Action::Windows => None,
            Action::Read => desktop::window(input.get("window")?.as_i64()? as isize),
            _ => self.state.seen.lock().unwrap().as_ref().map(|(w, _)| w.clone()),
        }
    }

    fn app(&self, input: &Value) -> String {
        self.window(input).map_or_else(|| "un programa".into(), |w| w.app)
    }

    fn label(&self, input: &Value) -> String {
        let find = || {
            let n = input.get("ref")?.as_u64()? as usize;
            self.state.seen.lock().unwrap().as_ref()?.1.get(n.checked_sub(1)?).cloned()
        };
        find().unwrap_or_default()
    }

    /// Comprar, enviar, borrar…: el permiso del programa no basta. Intro envía en muchos programas.
    fn needs_own_permission(&self, input: &Value) -> bool {
        match self.action {
            Action::Click => consequential(&self.label(input)),
            Action::Type => text(input, "text").contains('\n'),
            Action::Key => Combo::parse(text(input, "keys")).is_ok_and(|c| c.is_enter()),
            _ => false,
        }
    }
}

#[async_trait]
impl Tool for ComputerTool {
    fn spec(&self) -> ToolSpec {
        let reference = json!({ "type": "integer", "description": "Número entre corchetes de la última lectura" });
        let (name, description, properties, required) = match self.action {
            Action::Windows => (
                "computer_windows",
                "Lista las ventanas abiertas en el equipo del usuario, con el identificador que pide computer_read. \
                 Para abrir un programa que no lo esté usa run_command con Start-Process.",
                json!({}),
                vec![],
            ),
            Action::Read => (
                "computer_read",
                "Lee una ventana como lista de controles numerados y la elige para las demás herramientas computer_. \
                 Los números anteriores dejan de valer. No sirve para páginas web (usa browser_) ni para consolas \
                 (usa run_command).",
                json!({ "window": { "type": "integer", "description": "Identificador de computer_windows" } }),
                vec!["window"],
            ),
            Action::Click => (
                "computer_click",
                "Pulsa con el ratón un control de la ventana leída y devuelve cómo queda.",
                json!({ "ref": reference, "button": { "type": "string", "enum": ["left", "right", "double"] } }),
                vec!["ref"],
            ),
            Action::Type => (
                "computer_type",
                "Escribe texto con el teclado en la ventana leída, en `ref` o donde esté el cursor, sin borrar lo que \
                 haya. No sirve para contraseñas.",
                json!({ "ref": reference, "text": { "type": "string" } }),
                vec!["text"],
            ),
            Action::Key => (
                "computer_key",
                "Pulsa una tecla o combinación en la ventana leída: enter, escape, tab, ctrl+s, alt+f4, f5, down…",
                json!({ "keys": { "type": "string" } }),
                vec!["keys"],
            ),
            Action::Scroll => (
                "computer_scroll",
                "Gira la rueda del ratón sobre un control o sobre el centro de la ventana leída.",
                json!({ "ref": reference, "direction": { "type": "string", "enum": ["down", "up"] } }),
                vec!["direction"],
            ),
        };
        ToolSpec {
            name: name.into(),
            description: description.into(),
            input_schema: json!({ "type": "object", "properties": properties, "required": required }),
        }
    }

    fn risk(&self, input: &Value, _: &ToolContext) -> Risk {
        if self.needs_own_permission(input) { Risk::Sensitive } else { Risk::Execute }
    }

    fn summary(&self, input: &Value) -> String {
        let app = self.app(input);
        let label = self.label(input);
        match self.action {
            Action::Windows => "Ver qué ventanas hay abiertas".into(),
            Action::Read => match self.window(input) {
                Some(w) => format!("Leer la ventana «{}» ({app})", w.title),
                None => "Leer una ventana".into(),
            },
            Action::Click => format!("Pulsar «{label}» en {app}"),
            Action::Type if label.is_empty() => format!("Escribir en {app}"),
            Action::Type => format!("Escribir en «{label}» de {app}"),
            Action::Key => format!("Pulsar {} en {app}", text(input, "keys")),
            Action::Scroll => format!("Desplazar {app}"),
        }
    }

    fn grant_key(&self, input: &Value, _: &ToolContext) -> String {
        let app = self.app(input);
        if self.action == Action::Windows {
            return "computer:windows".into();
        }
        if self.needs_own_permission(input) {
            // Escribir con Intro y pulsar Intro son lo mismo.
            let what = if self.action == Action::Click { self.label(input) } else { "\n".into() };
            return format!("computer:{app}:{what}");
        }
        format!("computer:{app}")
    }

    fn grant_covers(&self, input: &Value) -> String {
        let app = self.app(input);
        if self.action == Action::Windows {
            return "ver los títulos de tus ventanas abiertas".into();
        }
        match self.needs_own_permission(input) {
            true if self.action == Action::Click => format!("pulsar «{}» en {app}, todas las veces", self.label(input)),
            true => format!("pulsar Intro en {app}, que puede enviar mensajes o aceptar avisos"),
            false => format!(
                "leer y manejar {app} con ratón y teclado, incluido todo lo que tengas abierto en él; pulsar Intro, \
                 enviar o borrar se pregunta aparte"
            ),
        }
    }

    async fn run(&self, input: Value, _: &ToolContext) -> ToolOutput {
        self.act(input).await.into()
    }
}

/// Espera a que el usuario suelte el ratón y el teclado: a la vez, el texto y los clics se mezclarían.
async fn wait_for_pause() -> Result<(), String> {
    for _ in 0..25 {
        let before = desktop::last_input();
        tokio::time::sleep(Duration::from_millis(800)).await;
        if desktop::last_input() == before {
            return Ok(());
        }
    }
    Err("El usuario está usando el ratón o el teclado. Pídele que los suelte un momento y vuelve a intentarlo".into())
}

impl ComputerTool {
    async fn act(&self, input: Value) -> Result<String, String> {
        if self.action == Action::Windows {
            let list: Vec<String> = desktop::windows()
                .into_iter()
                .filter(|w| w.pid != std::process::id())
                .map(|w| format!("{}  {}  «{}»", w.id, w.app, w.title))
                .collect();
            return Ok(if list.is_empty() { "No hay ventanas abiertas".into() } else { list.join("\n") });
        }
        let window = self.window(&input).ok_or(match self.action {
            Action::Read => "Esa ventana no existe; mira las que hay con computer_windows",
            _ => "Lee antes una ventana con computer_read",
        })?;
        check_allowed(&window)?;
        if self.action != Action::Read {
            wait_for_pause().await?;
        }
        let desktop = self.state.desktop.get_or_init(Desktop::start);
        let target = window.clone();
        match self.action {
            Action::Click => {
                let input: ClickInput = parse(input)?;
                let button = match input.button.as_str() {
                    "right" => Button::Right,
                    "double" => Button::Double,
                    _ => Button::Left,
                };
                desktop.run(move |w| w.click(&target, input.r#ref, button)).await?;
            }
            Action::Type => {
                let input: TypeInput = parse(input)?;
                if let Some(n) = input.r#ref {
                    let target = target.clone();
                    desktop.run(move |w| w.focus(&target, n)).await?;
                }
                // A trozos: así se puede detener, y se comprueba que la ventana sigue delante.
                let chars: Vec<char> = input.text.chars().collect();
                for piece in chars.chunks(40) {
                    let (target, piece) = (target.clone(), piece.iter().collect::<String>());
                    desktop.run(move |w| w.type_text(&target, &piece)).await?;
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            }
            Action::Key => {
                let combo = Combo::parse(&parse::<KeyInput>(input)?.keys)?;
                desktop.run(move |w| w.press(&target, &combo)).await?;
            }
            Action::Scroll => {
                let input: ScrollInput = parse(input)?;
                desktop.run(move |w| w.scroll(&target, input.r#ref, input.direction == "up")).await?;
            }
            Action::Read | Action::Windows => {}
        }
        if self.action != Action::Read {
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        if desktop::window(window.id).is_none() {
            self.state.seen.lock().unwrap().take();
            return Ok("Hecho. La ventana se cerró.".into());
        }
        let target = window.clone();
        let reading = desktop.run(move |w| w.read(target)).await?;
        *self.state.seen.lock().unwrap() = Some((window.clone(), reading.labels));
        let body = if reading.text.is_empty() {
            "(La ventana no expone sus controles: no se puede manejar con estas herramientas)"
        } else {
            &reading.text
        };
        Ok(format!("Ventana «{}» ({})\n{}", window.title, window.app, super::truncate_middle(body, 16_000)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Workspace;

    fn window(app: &str, pid: u32) -> Window {
        Window { id: 1, title: "t".into(), pid, app: app.into() }
    }

    #[test]
    fn some_programs_are_off_limits() {
        for app in ["kyo-agent", "windowsterminal", "chrome", "consent", "keepassxc"] {
            assert!(check_allowed(&window(app, 1)).is_err(), "{app}");
        }
        assert!(check_allowed(&window("loquesea", std::process::id())).is_err());
        assert!(check_allowed(&window("notepad", 1)).is_ok());
    }

    #[test]
    fn combos() {
        assert!(Combo::parse("Enter").unwrap().is_enter());
        assert!(Combo::parse("ctrl+shift+s").is_ok());
        for bad in ["win+r", "alt+tab", "ctrl+esc", "", "f25"] {
            assert!(Combo::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn enter_and_consequences_are_asked_apart() {
        let ctx = ToolContext::new(Workspace::open(std::env::temp_dir()).unwrap());
        let state = Arc::new(State::default());
        *state.seen.lock().unwrap() = Some((window("chat", 1), vec!["Archivo".into(), "Enviar".into()]));
        let tool = |action| ComputerTool { action, state: state.clone() };
        let (click, write, key) = (tool(Action::Click), tool(Action::Type), tool(Action::Key));
        assert_eq!(click.risk(&json!({ "ref": 1 }), &ctx), Risk::Execute);
        assert_eq!(click.risk(&json!({ "ref": 2 }), &ctx), Risk::Sensitive);
        assert_eq!(click.grant_key(&json!({ "ref": 1 }), &ctx), write.grant_key(&json!({ "text": "a" }), &ctx));
        assert_eq!(write.risk(&json!({ "text": "a\n" }), &ctx), Risk::Sensitive);
        assert_eq!(key.risk(&json!({ "keys": "enter" }), &ctx), Risk::Sensitive);
        assert_eq!(key.risk(&json!({ "keys": "ctrl+s" }), &ctx), Risk::Execute);
    }

    /// Maneja una ventana de verdad: `cargo test -- --ignored computer_real`.
    #[tokio::test]
    #[ignore = "mueve el ratón y escribe"]
    async fn computer_real() {
        const FORM: &str = "Add-Type -AssemblyName System.Windows.Forms; $f = New-Object Windows.Forms.Form; \
            $f.Text = 'Prueba Kyo'; $t = New-Object Windows.Forms.TextBox; $t.AccessibleName = 'Nombre'; \
            $p = New-Object Windows.Forms.TextBox; $p.Top = 40; $p.UseSystemPasswordChar = $true; $p.AccessibleName = 'Clave'; \
            $b = New-Object Windows.Forms.Button; $b.Top = 80; $b.Text = 'Saludar'; \
            $b.add_Click({ $b.Text = 'Hola ' + $t.Text }); $f.Controls.AddRange(@($t, $p, $b)); [void]$f.ShowDialog()";
        let mut child = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", FORM])
            .spawn()
            .unwrap();
        let mut found = None;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            found = desktop::windows().into_iter().find(|w| w.title == "Prueba Kyo");
            if found.is_some() {
                break;
            }
        }
        let result = tokio::spawn(async move {
            let target = found.expect("no se abrió la ventana");
            let desktop = Desktop::start();
            let find = |labels: &[String], name: &str| labels.iter().position(|l| l.contains(name)).unwrap() + 1;
            let read = |w: Window| desktop.run(move |d| d.read(w));
            let page = read(target.clone()).await.unwrap();
            println!("{}", page.text);
            let (name, secret, button) =
                (find(&page.labels, "Nombre"), find(&page.labels, "Clave"), find(&page.labels, "Saludar"));
            let t = target.clone();
            assert!(desktop.run(move |d| d.focus(&t, secret)).await.is_err(), "no escribe contraseñas");
            let t = target.clone();
            desktop
                .run(move |d| {
                    d.focus(&t, name)?;
                    d.type_text(&t, "Ana ñ €")?;
                    d.click(&t, button, Button::Left)
                })
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
            let page = read(target.clone()).await.unwrap();
            println!("{}\ndelante: {:?}", page.text, desktop::front());
            assert!(page.labels.iter().any(|l| l == "Hola Ana ñ €"));
        })
        .await;
        let _ = child.kill();
        let _ = child.wait();
        result.unwrap();
    }
}
