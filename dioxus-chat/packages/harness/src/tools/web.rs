//! Peticiones web con sesión iniciada. El modelo usa la sesión, pero no ve ni las credenciales ni
//! los tokens: viven en memoria, separados por origen, hasta que se cierra la sesión del agente.

use super::{parse, text, truncate_middle, Tool, ToolContext, ToolOutput, ToolSpec};
use crate::credentials::{CredentialKind, CredentialPrompter, CredentialRequest, Credentials, Secret, HIDDEN};
use crate::permission::Risk;
use async_trait::async_trait;
use regex::Regex;
use reqwest::cookie::{CookieStore, Jar};
use reqwest::{redirect, Client, Method, RequestBuilder, Response};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use url::{Host, Url};

const MAX_BODY: usize = 1024 * 1024;
const SIGN_IN_BODY_CHARS: usize = 4_000;

/// `web_sign_in` y `web_request`, con las sesiones compartidas entre ambas.
pub fn web_tools(prompter: Arc<dyn CredentialPrompter>) -> [Arc<dyn Tool>; 2] {
    let sites = Arc::new(Sites::default());
    [Arc::new(WebSignIn { sites: sites.clone(), prompter }), Arc::new(WebRequest { sites })]
}

/// Sesión con un origen. Cada uno tiene sus propias cookies: nada pasa de un sitio a otro.
#[derive(Clone)]
struct Site {
    client: Client,
    cookies: Arc<Jar>,
    bearer: Option<Arc<Secret>>,
}

#[derive(Default)]
struct Sites(Mutex<HashMap<String, Site>>);

impl Sites {
    fn get(&self, url: &Url) -> Result<Site, String> {
        let mut sites = self.0.lock().unwrap();
        if let Some(site) = sites.get(&origin(url)) {
            return Ok(site.clone());
        }
        let cookies = Arc::new(Jar::default());
        let client = Client::builder()
            .user_agent(concat!("Kyo-Desktop/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .cookie_provider(cookies.clone())
            // Salir del origen llevaría las credenciales o la sesión a otro servidor.
            .redirect(redirect::Policy::custom(|attempt| {
                let same = attempt.previous().first().is_some_and(|first| first.origin() == attempt.url().origin());
                if same && attempt.previous().len() <= 10 { attempt.follow() } else { attempt.stop() }
            }))
            .build()
            .map_err(|e| e.to_string())?;
        let site = Site { client, cookies, bearer: None };
        sites.insert(origin(url), site.clone());
        Ok(site)
    }

    fn set_bearer(&self, url: &Url, token: Secret) {
        if let Some(site) = self.0.lock().unwrap().get_mut(&origin(url)) {
            site.bearer = Some(Arc::new(token));
        }
    }
}

fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// Solo HTTPS, salvo en este mismo equipo.
fn check_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|e| format!("Dirección no válida: {e}"))?;
    let local = match url.host() {
        Some(Host::Domain(d)) => d == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    // `https://banco.com@otro.com` va a otro.com.
    if !url.username().is_empty() || url.password().is_some() {
        return Err("La dirección no puede llevar usuario ni contraseña".into());
    }
    match url.scheme() {
        "https" => Ok(url),
        "http" if local => Ok(url),
        _ => Err("Solo se admite https:// (o http:// en localhost)".into()),
    }
}

struct Reply {
    status: reqwest::StatusCode,
    path: String,
    /// Destino de una redirección a otro sitio, que no se siguió.
    elsewhere: Option<String>,
    kind: String,
    body: String,
}

async fn send(request: RequestBuilder) -> Result<Reply, String> {
    let response = request
        .send()
        .await
        .map_err(|e| format!("No se pudo conectar: {}", crate::http::root_cause(&e)))?;
    let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let kind = header("content-type").to_lowercase();
    // Solo el origen: la dirección completa puede llevar un código de acceso.
    let elsewhere = response
        .status()
        .is_redirection()
        .then(|| response.url().join(header("location")).ok())
        .flatten()
        .map(|u| origin(&u));
    let (status, path) = (response.status(), response.url().path().to_string());
    let body = read_body(response).await?;
    Ok(Reply { status, path, elsewhere, kind, body })
}

async fn read_body(mut response: Response) -> Result<String, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "Se cortó la respuesta")? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_BODY {
            bytes.truncate(MAX_BODY);
            break;
        }
    }
    if bytes.contains(&0) {
        return Ok(format!("(contenido binario de {} bytes)", bytes.len()));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

impl Reply {
    fn head(&self) -> String {
        let mut head = format!("HTTP {} en {}", self.status.as_u16(), self.path);
        if let Some(to) = &self.elsewhere {
            head.push_str(&format!("\nRedirige a otro sitio ({to}); no se siguió."));
        }
        head
    }

    fn json(&self) -> Option<Value> {
        // Un cuerpo JSON mal etiquetado también puede traer un token.
        serde_json::from_str(&self.body).ok().filter(|v: &Value| v.is_object() || v.is_array())
    }
}

/// Claves habituales del token de acceso, por orden de preferencia.
const ACCESS_KEYS: [&str; 5] = ["access_token", "accessToken", "jwt", "id_token", "idToken"];
const OTHER_TOKEN_KEYS: [&str; 2] = ["refresh_token", "refreshToken"];
/// Textos de una respuesta de acceso que ayudan a saber si funcionó.
const MESSAGE_KEYS: [&str; 7] = ["message", "error", "error_description", "detail", "title", "status", "mensaje"];

fn find_text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    match value {
        Value::Object(map) => map
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| map.values().find_map(|v| find_text(v, key))),
        Value::Array(list) => list.iter().find_map(|v| find_text(v, key)),
        _ => None,
    }
}

/// Oculta los textos de un JSON para los que `hide(clave)` sea cierto.
fn mask(value: &mut Value, key: &str, hide: &dyn Fn(&str) -> bool) {
    match value {
        Value::Object(map) => map.iter_mut().for_each(|(k, v)| mask(v, k, hide)),
        Value::Array(list) => list.iter_mut().for_each(|v| mask(v, key, hide)),
        Value::String(s) if hide(key) => *s = HIDDEN.into(),
        _ => {}
    }
}

struct WebSignIn {
    sites: Arc<Sites>,
    prompter: Arc<dyn CredentialPrompter>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Format {
    #[default]
    Form,
    Json,
}

#[derive(Deserialize)]
struct Field {
    name: String,
    kind: CredentialKind,
}

#[derive(Deserialize)]
struct SignInInput {
    url: String,
    #[serde(default)]
    format: Format,
    fields: Vec<Field>,
    #[serde(default)]
    extra_fields: BTreeMap<String, String>,
    token_field: Option<String>,
}

impl SignInInput {
    fn check(&self) -> Result<Url, String> {
        let url = check_url(&self.url)?;
        if self.fields.is_empty() {
            return Err("Indica al menos un campo en `fields`".into());
        }
        for (i, f) in self.fields.iter().enumerate() {
            let repeated = self.fields[..i].iter().any(|o| o.kind == f.kind || o.name == f.name);
            if repeated || self.extra_fields.contains_key(&f.name) {
                return Err(format!("El campo «{}» está repetido", f.name));
            }
        }
        Ok(url)
    }

    fn body(&self, request: RequestBuilder, given: &Credentials) -> Result<RequestBuilder, String> {
        let mut pairs: Vec<(&str, &str)> =
            self.extra_fields.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        for f in &self.fields {
            let secret = given.get(f.kind).ok_or("Faltan datos en el formulario")?;
            pairs.push((&f.name, secret.expose()));
        }
        Ok(match self.format {
            Format::Form => request.form(&pairs),
            Format::Json => request.json(&pairs.into_iter().collect::<BTreeMap<_, _>>()),
        })
    }
}

#[async_trait]
impl Tool for WebSignIn {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_sign_in".into(),
            description: "Inicia sesión en una web o API. La app muestra al usuario un formulario seguro, envía \
                          sus datos por POST directamente a `url` y conserva la sesión solo en memoria para \
                          web_request. Tú nunca ves las credenciales ni los tokens; no los pidas por el chat ni \
                          los pongas en `extra_fields`. Antes, lee la página de acceso con web_request para \
                          conocer la dirección a la que envía, los nombres de los campos y los campos ocultos \
                          (p. ej. CSRF). Después, comprueba con web_request que la sesión funciona."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Dirección que recibe el formulario de acceso" },
                    "format": { "type": "string", "enum": ["form", "json"], "description": "Por defecto form" },
                    "fields": {
                        "type": "array",
                        "description": "Datos que se piden al usuario, uno de cada tipo como máximo",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string", "description": "Nombre del campo en la petición" },
                                "kind": { "type": "string", "enum": ["username", "password", "code"], "description": "code: código de un solo uso" }
                            },
                            "required": ["name", "kind"]
                        }
                    },
                    "extra_fields": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Campos no secretos que exige el formulario"
                    },
                    "token_field": {
                        "type": "string",
                        "description": "Clave del token en la respuesta JSON, si no es una habitual como access_token"
                    }
                },
                "required": ["url", "fields"]
            }),
        }
    }
    fn risk(&self, _: &Value, _: &ToolContext) -> Risk {
        Risk::Execute
    }
    /// El formulario ya enseña el destino y se puede rechazar.
    fn asks_user(&self) -> bool {
        true
    }
    fn summary(&self, input: &Value) -> String {
        format!("Iniciar sesión en {}", text(input, "url"))
    }
    async fn run(&self, input: Value, _: &ToolContext) -> ToolOutput {
        self.sign_in(input).await.into()
    }
}

impl WebSignIn {
    async fn sign_in(&self, input: Value) -> Result<String, String> {
        let input: SignInInput = parse(input)?;
        let url = input.check()?;
        let site = self.sites.get(&url)?;
        let request = CredentialRequest {
            origin: origin(&url),
            url: url.to_string(),
            fields: input.fields.iter().map(|f| f.kind).collect(),
        };
        let given = self.prompter.request(request).await.ok_or(
            "El usuario prefirió no iniciar sesión. No le pidas los datos por otra vía; pregúntale cómo seguir.",
        )?;

        let cookies = site.cookies.cookies(&url);
        let reply = send(input.body(site.client.post(url.clone()), &given)?).await?;
        let mut notes = vec![reply.head()];
        if site.cookies.cookies(&url) != cookies {
            notes.push("El sitio actualizó sus cookies.".into());
        }
        let shown = match reply.json() {
            Some(mut body) => {
                let token = match &input.token_field {
                    Some(key) => find_text(&body, key),
                    None => ACCESS_KEYS.iter().chain(&["token"]).find_map(|k| find_text(&body, k)),
                };
                if let Some(token) = token.filter(|_| reply.status.is_success()) {
                    self.sites.set_bearer(&url, Secret::new(token.into()));
                    notes.push("Token recibido: web_request lo enviará como Bearer a este sitio.".into());
                }
                let token_key = input.token_field.as_deref();
                mask(&mut body, "", &|k| !MESSAGE_KEYS.contains(&k) || token_key == Some(k));
                body.to_string()
            }
            None => reply.body,
        };
        notes.push("Esto no confirma el acceso: compruébalo con web_request.".into());
        // Se oculta antes de recortar: un corte a mitad de la contraseña la dejaría visible.
        let shown = truncate_middle(&given.redact(&shown), SIGN_IN_BODY_CHARS);
        let text = format!("{}\n\n{shown}", given.redact(&notes.join("\n")));
        if reply.status.is_client_error() || reply.status.is_server_error() { Err(text) } else { Ok(text) }
    }
}

struct WebRequest {
    sites: Arc<Sites>,
}

#[derive(Deserialize)]
struct RequestInput {
    url: String,
    method: Option<String>,
    json: Option<Value>,
    form: Option<Map<String, Value>>,
    #[serde(default)]
    readable: bool,
}

fn method(input: &Value) -> &str {
    input.get("method").and_then(Value::as_str).unwrap_or("GET")
}

#[async_trait]
impl Tool for WebRequest {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_request".into(),
            description: "Hace una petición HTTP y devuelve el estado y el cuerpo sin procesar (no ejecuta \
                          JavaScript). Usa la sesión iniciada con web_sign_in en ese mismo sitio, si la hay. No \
                          pongas contraseñas ni tokens en la petición."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "method": { "type": "string", "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"], "description": "Por defecto GET" },
                    "json": { "description": "Cuerpo JSON" },
                    "form": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Cuerpo de formulario" },
                    "readable": { "type": "boolean", "description": "true: solo el texto de una página HTML, para leer artículos o documentación. false (por defecto): HTML completo" }
                },
                "required": ["url"]
            }),
        }
    }
    /// También al leer: la dirección puede sacar datos del equipo.
    fn risk(&self, _: &Value, _: &ToolContext) -> Risk {
        Risk::Execute
    }
    fn summary(&self, input: &Value) -> String {
        format!("{} {}", method(input), text(input, "url"))
    }
    /// Leer se permite por sitio; lo demás, solo la petición idéntica.
    fn grant_key(&self, input: &Value, _: &ToolContext) -> String {
        match check_url(text(input, "url")) {
            Ok(url) if method(input) == "GET" => format!("web_request:GET:{}", origin(&url)),
            _ => format!("web_request:{input}"),
        }
    }
    fn grant_covers(&self, input: &Value) -> String {
        match check_url(text(input, "url")) {
            Ok(url) if method(input) == "GET" => format!("leer cualquier página de {}", origin(&url)),
            _ => "esta misma petición".into(),
        }
    }
    async fn run(&self, input: Value, _: &ToolContext) -> ToolOutput {
        self.request(input).await.into()
    }
}

impl WebRequest {
    async fn request(&self, input: Value) -> Result<String, String> {
        let input: RequestInput = parse(input)?;
        let url = check_url(&input.url)?;
        let method = match input.method.as_deref().unwrap_or("GET") {
            "GET" => Method::GET,
            "POST" => Method::POST,
            "PUT" => Method::PUT,
            "PATCH" => Method::PATCH,
            "DELETE" => Method::DELETE,
            other => return Err(format!("Método no admitido: {other}")),
        };
        if method == Method::GET && (input.json.is_some() || input.form.is_some()) {
            return Err("Una petición GET no lleva cuerpo".into());
        }
        let site = self.sites.get(&url)?;
        let mut request = site.client.request(method, url);
        if let Some(token) = &site.bearer {
            request = request.bearer_auth(token.expose());
        }
        request = match (&input.json, &input.form) {
            (Some(_), Some(_)) => return Err("Usa `json` o `form`, no ambos".into()),
            (Some(body), None) => request.json(body),
            (None, Some(body)) => request.form(body),
            (None, None) => request,
        };
        let reply = send(request).await?;
        let is_token = |k: &str| ACCESS_KEYS.contains(&k) || OTHER_TOKEN_KEYS.contains(&k);
        let mut body = match reply.json() {
            Some(mut v) if is_token_in(&v, &is_token) => {
                mask(&mut v, "", &is_token);
                v.to_string()
            }
            _ if input.readable && reply.kind.contains("html") => readable_text(&reply.body),
            _ => reply.body.clone(),
        };
        if let Some(token) = &site.bearer {
            body = token.redact(&body);
        }
        let kind = if reply.kind.is_empty() { "sin tipo" } else { &reply.kind };
        let text = format!("{}\n{kind}\n\n{body}", reply.head());
        if reply.status.is_client_error() || reply.status.is_server_error() { Err(text) } else { Ok(text) }
    }
}

/// Texto de una página, sin código ni etiquetas. Conserva los saltos entre bloques.
fn readable_text(html: &str) -> String {
    static RULES: OnceLock<[Regex; 4]> = OnceLock::new();
    let [hidden, breaks, tags, blank] = RULES.get_or_init(|| {
        [
            r"(?is)<!--.*?-->|<head\b.*?</head>|<script\b.*?</script>|<style\b.*?</style>|<svg\b.*?</svg>|<noscript\b.*?</noscript>",
            r"(?i)</?(?:p|div|br|li|ul|ol|tr|table|h[1-6]|section|article|header|footer|nav|pre|blockquote)\b[^>]*>",
            r"<[^>]*>",
            r"\s*\n\s*",
        ]
        .map(|r| Regex::new(r).expect("expresión válida"))
    });
    let text = hidden.replace_all(html, " ").replace(['\n', '\r', '\t'], " ");
    let text = breaks.replace_all(&text, "\n");
    let text = tags.replace_all(&text, " ");
    let mut text = blank.replace_all(&text, "\n").into_owned();
    // `&amp;` al final: antes convertiría `&amp;lt;` en una etiqueta.
    for (entity, plain) in [
        ("&nbsp;", " "), ("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#39;", "'"), ("&#x27;", "'"), ("&deg;", "°"),
        ("&aacute;", "á"), ("&eacute;", "é"), ("&iacute;", "í"), ("&oacute;", "ó"), ("&uacute;", "ú"), ("&ntilde;", "ñ"),
        ("&amp;", "&"),
    ] {
        text = text.replace(entity, plain);
    }
    text.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
}

fn is_token_in(value: &Value, is_token: &dyn Fn(&str) -> bool) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(k, v)| is_token(k) || is_token_in(v, is_token)),
        Value::Array(list) => list.iter().any(|v| is_token_in(v, is_token)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_become_text() {
        let html = "<head><title>x</title></head><body><script>if (a<b) {}</script><h1>Clima &amp; tiempo</h1>\
                    <p>Hoy\n <b>12&deg;C</b></p><!-- no --><ul><li>uno<li>&amp;lt;dos</ul>";
        assert_eq!(readable_text(html), "Clima & tiempo\nHoy 12°C\nuno\n&lt;dos");
    }

    #[test]
    fn only_safe_addresses() {
        for ok in ["https://a.com/login", "http://localhost:3000", "http://127.0.0.1/x", "http://[::1]:8080/"] {
            assert!(check_url(ok).is_ok(), "{ok}");
        }
        for bad in ["http://a.com", "http://localhost.a.com", "https://a.com@b.com/", "file:///c:/x", "hola"] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }
}
