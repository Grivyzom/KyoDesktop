//! Navegador visible del usuario. El modelo recibe la página como texto con los elementos numerados, así
//! que también sirve para modelos sin visión. El permiso es por sitio: si la página cambia de sitio, su
//! contenido no llega al modelo hasta que el usuario lo autorice.

mod cdp;

use super::{consequential, parse, text, Tool, ToolContext, ToolOutput, ToolSpec};
use crate::permission::Risk;
use async_trait::async_trait;
use cdp::Cdp;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;

const READ_JS: &str = include_str!("page.js");
const ACT_JS: &str = include_str!("act.js");
/// Caracteres de página por lectura.
const PART: usize = 12_000;

/// Herramientas para manejar el navegador, con una misma pestaña compartida entre ellas.
pub fn browser_tools() -> Vec<Arc<dyn Tool>> {
    let browser = Arc::new(Browser::default());
    [Action::Open, Action::Read, Action::Click, Action::Type, Action::Scroll]
        .into_iter()
        .map(|action| Arc::new(BrowserTool { action, browser: browser.clone() }) as Arc<dyn Tool>)
        .collect()
}

#[derive(Default)]
struct Browser {
    tab: tokio::sync::Mutex<Option<Tab>>,
    /// Lo último que se sabe de la página; con ello se pide permiso.
    page: Mutex<Page>,
}

struct Tab {
    cdp: Arc<Cdp>,
    target: String,
    session: String,
    /// Mundo aislado de la última lectura. Deja de existir si la página navega.
    world: Option<i64>,
}

#[derive(Clone, Default)]
struct Page {
    /// Vacío: no hay ninguna página abierta.
    origin: String,
    refs: Vec<Ref>,
}

#[derive(Clone, Deserialize)]
struct Ref {
    label: String,
    search: bool,
}

#[derive(Deserialize)]
struct Snapshot {
    origin: String,
    url: String,
    title: String,
    text: String,
    cut: bool,
    refs: Vec<Ref>,
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Open,
    Read,
    Click,
    Type,
    Scroll,
}

struct BrowserTool {
    action: Action,
    browser: Arc<Browser>,
}

#[derive(Deserialize)]
struct OpenInput {
    url: String,
}
#[derive(Deserialize)]
struct ReadInput {
    #[serde(default)]
    from: usize,
}
#[derive(Deserialize)]
struct ClickInput {
    r#ref: usize,
}
#[derive(Deserialize)]
struct TypeInput {
    r#ref: usize,
    text: String,
    #[serde(default)]
    submit: bool,
}
#[derive(Deserialize)]
struct ScrollInput {
    direction: String,
}

/// Solo páginas web: nada de archivos locales ni páginas internas del navegador.
fn web_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw.trim()).map_err(|e| format!("Dirección no válida: {e}"))?;
    if !matches!(url.scheme(), "https" | "http") {
        return Err("Solo se pueden abrir direcciones http:// y https://".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("La dirección no puede llevar usuario ni contraseña".into());
    }
    Ok(url)
}

impl BrowserTool {
    fn page(&self) -> Page {
        self.browser.page.lock().unwrap().clone()
    }

    /// Sitio al que afecta la llamada.
    fn origin(&self, input: &Value) -> String {
        match self.action {
            Action::Open => web_url(text(input, "url")).map(|u| u.origin().ascii_serialization()).unwrap_or_default(),
            _ => self.page().origin,
        }
    }

    fn target(&self, input: &Value) -> Option<Ref> {
        let n = input.get("ref").and_then(Value::as_u64)? as usize;
        self.page().refs.get(n.checked_sub(1)?).cloned()
    }

    /// Comprar, enviar, borrar…: el permiso del sitio no basta.
    fn needs_own_permission(&self, input: &Value) -> bool {
        match (self.action, self.target(input)) {
            (Action::Click, Some(t)) => consequential(&t.label),
            (Action::Type, Some(t)) => input["submit"] == true && !t.search,
            _ => false,
        }
    }
}

#[async_trait]
impl Tool for BrowserTool {
    fn spec(&self) -> ToolSpec {
        let reference = json!({ "type": "integer", "description": "Número entre corchetes de la última lectura" });
        let (name, description, properties, required) = match self.action {
            Action::Open => (
                "browser_open",
                "Abre una dirección en el navegador del usuario, a la vista, y devuelve la página como texto con los \
                 elementos numerados. Úsala para todo lo que necesite un navegador real: páginas con JavaScript, \
                 sesiones iniciadas, formularios. Si hay que iniciar sesión, pide al usuario que lo haga él en esa \
                 ventana y espera a que lo confirme. No resuelvas CAPTCHA.",
                json!({ "url": { "type": "string" } }),
                vec!["url"],
            ),
            Action::Read => (
                "browser_read",
                "Vuelve a leer la página abierta en el navegador. Los números de lecturas anteriores dejan de valer.",
                json!({ "from": { "type": "integer", "description": "Carácter desde el que seguir en una página larga" } }),
                vec![],
            ),
            Action::Click => (
                "browser_click",
                "Hace clic en un elemento de la página y devuelve cómo queda.",
                json!({ "ref": reference }),
                vec!["ref"],
            ),
            Action::Type => (
                "browser_type",
                "Sustituye el contenido de un campo, o elige una opción de una lista por su texto, y devuelve cómo \
                 queda la página. No sirve para contraseñas, códigos ni tarjetas: eso lo escribe el usuario.",
                json!({
                    "ref": reference,
                    "text": { "type": "string" },
                    "submit": { "type": "boolean", "description": "Pulsar Intro después" }
                }),
                vec!["ref", "text"],
            ),
            Action::Scroll => (
                "browser_scroll",
                "Desplaza la página una pantalla, para que cargue más contenido, y la devuelve.",
                json!({ "direction": { "type": "string", "enum": ["down", "up"] } }),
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
        let site = self.origin(input);
        let label = self.target(input).map_or_else(|| "un elemento".into(), |t| format!("«{}»", t.label));
        match self.action {
            Action::Open => format!("Abrir {} en el navegador", text(input, "url")),
            Action::Read => format!("Leer la página de {site}"),
            Action::Click => format!("Pulsar {label} en {site}"),
            Action::Type if input["submit"] == true => format!("Escribir en {label} de {site} y enviarlo"),
            Action::Type => format!("Escribir en {label} de {site}"),
            Action::Scroll => format!("Desplazar la página de {site}"),
        }
    }

    fn grant_key(&self, input: &Value, _: &ToolContext) -> String {
        let site = self.origin(input);
        if self.needs_own_permission(input) {
            let label = self.target(input).map(|t| t.label).unwrap_or_default();
            return format!("browser:{site}:{}:{label}", self.spec().name);
        }
        format!("browser:{site}")
    }

    fn grant_covers(&self, input: &Value) -> String {
        let site = self.origin(input);
        if self.needs_own_permission(input) {
            return format!("esta misma acción en {site}, todas las veces");
        }
        format!("leer y manejar {site} en el navegador, con la sesión que tengas iniciada; comprar, enviar o borrar se pregunta aparte")
    }

    async fn run(&self, input: Value, _: &ToolContext) -> ToolOutput {
        self.act(input).await.into()
    }
}

impl BrowserTool {
    async fn act(&self, input: Value) -> Result<String, String> {
        // El permiso se dio para este sitio.
        let allowed = self.origin(&input);
        let mut slot = self.browser.tab.lock().await;
        let mut from = 0;
        if self.action == Action::Open {
            let url = web_url(&parse::<OpenInput>(input)?.url)?;
            let mut tab = match slot.take() {
                Some(tab) if tab.is_alive().await => tab,
                _ => Tab::create().await?,
            };
            let result = tab.navigate(&url).await;
            *slot = Some(tab);
            result?;
        } else {
            let tab = slot.as_mut().ok_or("No hay ninguna página abierta; usa browser_open")?;
            match self.action {
                Action::Read => from = parse::<ReadInput>(input)?.from,
                Action::Click => tab.click(parse::<ClickInput>(input)?.r#ref).await?,
                Action::Type => tab.type_text(parse(input)?).await?,
                Action::Scroll => tab.scroll(&parse::<ScrollInput>(input)?.direction).await?,
                Action::Open => unreachable!(),
            }
            if self.action != Action::Read {
                tab.follow_new_tab().await?;
            }
        }
        let tab = slot.as_mut().ok_or("No hay ninguna página abierta")?;
        if self.action != Action::Read {
            tab.settle().await;
        }
        let snapshot = tab.read().await?;
        *self.browser.page.lock().unwrap() = Page { origin: snapshot.origin.clone(), refs: snapshot.refs.clone() };
        if snapshot.origin != allowed {
            return Ok(format!(
                "El navegador está ahora en otro sitio: {}. Para ver la página usa browser_read; se pedirá permiso al usuario.",
                snapshot.origin
            ));
        }
        Ok(render(&snapshot, from, tab.cdp.own_profile))
    }
}

fn render(page: &Snapshot, from: usize, own_profile: bool) -> String {
    let total = page.text.chars().count();
    let part: String = page.text.chars().skip(from).take(PART).collect();
    let end = from + part.chars().count();
    let mut out = format!("Página: {}\nDirección: {}\n", page.title, page.url);
    if !own_profile {
        out.push_str("(Ventana de Kyo, aparte del navegador habitual: puede no tener iniciadas las sesiones del usuario.)\n");
    }
    out.push('\n');
    out.push_str(if part.is_empty() { "(sin texto visible)" } else { &part });
    if end < total {
        out.push_str(&format!("\n\n[Hay más: usa browser_read con from={end}]"));
    } else if page.cut {
        out.push_str("\n\n[La página es demasiado larga y se cortó aquí]");
    }
    out
}

impl Tab {
    async fn create() -> Result<Self, String> {
        let cdp = cdp::browser().await?;
        let target = cdp.call("", "Target.createTarget", json!({ "url": "about:blank" })).await?;
        let target = target["targetId"].as_str().ok_or("El navegador no abrió la pestaña")?.to_string();
        Self::attach(cdp, target).await
    }

    async fn attach(cdp: Arc<Cdp>, target: String) -> Result<Self, String> {
        let reply = cdp.call("", "Target.attachToTarget", json!({ "targetId": target, "flatten": true })).await?;
        let session = reply["sessionId"].as_str().ok_or("El navegador no dio acceso a la pestaña")?.to_string();
        cdp.call(&session, "Page.enable", json!({})).await?;
        Ok(Self { cdp, target, session, world: None })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.cdp.call(&self.session, method, params).await
    }

    async fn is_alive(&self) -> bool {
        self.cdp.is_open() && self.cdp.call("", "Target.getTargetInfo", json!({ "targetId": self.target })).await.is_ok()
    }

    async fn navigate(&mut self, url: &Url) -> Result<(), String> {
        self.world = None;
        let _ = self.call("Page.bringToFront", json!({})).await;
        let reply = self.call("Page.navigate", json!({ "url": url.as_str() })).await?;
        match reply["errorText"].as_str().filter(|e| !e.is_empty()) {
            Some(e) => Err(format!("No se pudo abrir la página: {e}")),
            None => Ok(()),
        }
    }

    async fn evaluate(&self, expression: &str, world: i64) -> Result<Value, String> {
        let params = json!({ "expression": expression, "contextId": world, "returnByValue": true });
        let mut reply = self.call("Runtime.evaluate", params).await?;
        if reply.get("exceptionDetails").is_some() {
            return Err("No se pudo leer la página".into());
        }
        Ok(reply["result"]["value"].take())
    }

    /// Espera a que la página termine de cargar, sin pasar de unos segundos.
    async fn settle(&mut self) {
        for _ in 0..16 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let params = json!({ "expression": "document.readyState", "returnByValue": true });
            match self.call("Runtime.evaluate", params).await {
                Ok(v) if v["result"]["value"] == "complete" => break,
                Err(_) if !self.cdp.is_open() => break,
                _ => {}
            }
        }
        // Muchas páginas dibujan su contenido justo después de cargar.
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    async fn read(&mut self) -> Result<Snapshot, String> {
        let mut last = String::new();
        // Una navegación a mitad de la lectura la invalida.
        for _ in 0..3 {
            match self.try_read().await {
                Ok(s) => return Ok(s),
                Err(e) => last = e,
            }
            if !self.cdp.is_open() || last.contains("aviso") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        Err(last)
    }

    async fn try_read(&mut self) -> Result<Snapshot, String> {
        self.world = None;
        let tree = self.call("Page.getFrameTree", json!({})).await?;
        let params = json!({ "frameId": tree["frameTree"]["frame"]["id"], "worldName": "kyo" });
        let world = self.call("Page.createIsolatedWorld", params).await?["executionContextId"]
            .as_i64()
            .ok_or("No se pudo leer la página")?;
        let value = self.evaluate(READ_JS, world).await?;
        let snapshot = serde_json::from_value(value).map_err(|_| "No se pudo leer la página")?;
        self.world = Some(world);
        Ok(snapshot)
    }

    async fn act(&self, n: usize, action: &str, text: &str) -> Result<Value, String> {
        const CHANGED: &str = "La página cambió desde la última lectura; usa browser_read";
        let world = self.world.ok_or(CHANGED)?;
        let expression = format!("({})({n}, {}, {})", ACT_JS.trim(), json!(action), json!(text));
        let reply = self.evaluate(&expression, world).await.map_err(|e| {
            if e.contains("context") { CHANGED.to_string() } else { e }
        })?;
        match reply["error"].as_str() {
            Some(e) => Err(e.into()),
            None => Ok(reply),
        }
    }

    async fn click(&self, n: usize) -> Result<(), String> {
        self.call("Page.bringToFront", json!({})).await?;
        let at = self.act(n, "click", "").await?;
        for kind in ["mouseMoved", "mousePressed", "mouseReleased"] {
            let button = if kind == "mouseMoved" { "none" } else { "left" };
            let event = json!({ "type": kind, "x": at["x"], "y": at["y"], "button": button, "clickCount": 1 });
            self.call("Input.dispatchMouseEvent", event).await?;
        }
        Ok(())
    }

    async fn type_text(&self, input: TypeInput) -> Result<(), String> {
        self.call("Page.bringToFront", json!({})).await?;
        let state = self.act(input.r#ref, "type", &input.text).await?;
        if state["focused"] == true {
            if input.text.is_empty() {
                self.key("Backspace", 8, "").await?;
            } else {
                self.call("Input.insertText", json!({ "text": input.text })).await?;
            }
            if input.submit {
                self.key("Enter", 13, "\r").await?;
            }
        }
        Ok(())
    }

    async fn key(&self, key: &str, code: u32, text: &str) -> Result<(), String> {
        for kind in ["keyDown", "keyUp"] {
            let mut event = json!({ "type": kind, "key": key, "code": key, "windowsVirtualKeyCode": code });
            if kind == "keyDown" && !text.is_empty() {
                event["text"] = text.into();
            }
            self.call("Input.dispatchKeyEvent", event).await?;
        }
        Ok(())
    }

    async fn scroll(&self, direction: &str) -> Result<(), String> {
        let sign = if direction == "up" { "-" } else { "" };
        let world = self.world.ok_or("La página cambió desde la última lectura; usa browser_read")?;
        self.evaluate(&format!("scrollBy({{ top: {sign}innerHeight * 0.9, behavior: 'instant' }})"), world).await?;
        Ok(())
    }

    /// Si la página abrió otra pestaña, se sigue en ella.
    async fn follow_new_tab(&mut self) -> Result<(), String> {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let targets = self.cdp.call("", "Target.getTargets", json!({})).await?;
        let opened = targets["targetInfos"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["type"] == "page" && t["openerId"] == self.target.as_str() && t["attached"] == false);
        if let Some(target) = opened.and_then(|t| t["targetId"].as_str()) {
            *self = Self::attach(self.cdp.clone(), target.to_string()).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Workspace;

    #[test]
    fn only_web_pages() {
        for bad in ["file:///C:/x", "chrome://settings", "javascript:alert(1)", "https://banco.com@otro.com", "hola"] {
            assert!(web_url(bad).is_err(), "{bad}");
        }
        assert!(web_url("http://192.168.1.1/").is_ok());
    }

    #[test]
    fn permission_is_per_site_and_apart_for_consequences() {
        let ctx = ToolContext::new(Workspace::open(std::env::temp_dir()).unwrap());
        let browser = Arc::new(Browser::default());
        let label = |l: &str, search| Ref { label: l.into(), search };
        *browser.page.lock().unwrap() = Page {
            origin: "https://tienda.com".into(),
            refs: vec![label("Ver más", false), label("Comprar ahora", false), label("Buscar", true)],
        };
        let tool = |action| BrowserTool { action, browser: browser.clone() };
        let open = tool(Action::Open);
        let site = open.grant_key(&json!({ "url": "https://tienda.com/a" }), &ctx);
        assert_ne!(site, open.grant_key(&json!({ "url": "https://otra.com/a" }), &ctx));

        let click = tool(Action::Click);
        assert_eq!(click.grant_key(&json!({ "ref": 1 }), &ctx), site);
        assert_ne!(click.grant_key(&json!({ "ref": 2 }), &ctx), site);
        assert_eq!(click.risk(&json!({ "ref": 2 }), &ctx), Risk::Sensitive);
        let write = tool(Action::Type);
        assert_eq!(write.risk(&json!({ "ref": 1, "text": "x", "submit": true }), &ctx), Risk::Sensitive);
        assert_eq!(write.risk(&json!({ "ref": 3, "text": "x", "submit": true }), &ctx), Risk::Execute);
    }

    /// Abre el navegador de verdad: `cargo test -- --ignored browser_real`.
    #[tokio::test]
    #[ignore = "abre una ventana del navegador"]
    async fn browser_real() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const HTML: &str = "<title>Prueba</title><h1>Hola</h1><p style='display:none'>OCULTO</p>\
            <input id=q placeholder=Nombre><input type=password placeholder=Clave value=secreta>\
            <select aria-label=Color><option>Rojo<option>Azul</select>\
            <button onclick=\"r.textContent='Saludo a '+q.value+' '+event.isTrusted\">Saludar</button><p id=r></p>\
            <a href=/otra target=_blank>Otra</a>";
        let serve = || async {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = server.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((mut s, _)) = server.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0; 4096];
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let (extra, body) = if request.starts_with("GET /fuera") {
                            (format!("Location: http://localhost:{port}/\r\n"), "")
                        } else if request.starts_with("GET /otra") {
                            (String::new(), "<title>Segunda</title>pestaña nueva")
                        } else {
                            (String::new(), HTML)
                        };
                        let status = if extra.is_empty() { "200 OK" } else { "302 Found" };
                        let _ = s.write_all(format!(
                            "HTTP/1.1 {status}\r\n{extra}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        ).as_bytes()).await;
                    });
                }
            });
            port
        };
        let port = serve().await;
        let ctx = ToolContext::new(Workspace::open(std::env::temp_dir()).unwrap());
        let tools = browser_tools();
        let run = |i: usize, input: Value| tools[i].run(input, &ctx);
        let page = run(0, json!({ "url": format!("http://127.0.0.1:{port}/") })).await;
        println!("{}", page.content);
        assert!(!page.is_error && page.content.contains("# Hola") && page.content.contains("[1] campo «Nombre»"));
        assert!(!page.content.contains("OCULTO") && !page.content.contains("secreta"));
        assert!(run(3, json!({ "ref": 1, "text": "Ana ñ" })).await.content.contains("= Ana ñ"));
        assert!(run(3, json!({ "ref": 2, "text": "x" })).await.is_error, "no escribe contraseñas");
        assert!(run(3, json!({ "ref": 3, "text": "azul" })).await.content.contains("= Azul"));
        assert!(run(2, json!({ "ref": 4 })).await.content.contains("Saludo a Ana ñ true"));
        assert!(run(2, json!({ "ref": 5 })).await.content.contains("pestaña nueva"));
        let moved = run(0, json!({ "url": format!("http://127.0.0.1:{port}/fuera") })).await;
        println!("{}", moved.content);
        assert!(moved.content.contains("otro sitio") && !moved.content.contains("Hola"));
        assert!(run(1, json!({})).await.content.contains("# Hola"));
    }
}
