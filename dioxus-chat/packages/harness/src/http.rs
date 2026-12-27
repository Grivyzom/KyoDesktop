//! HTTP común a los proveedores sin SDK: petición con reintentos, errores legibles y eventos SSE.

use crate::provider::{ProviderError, SearchAnswer};
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;

const ATTEMPTS: u32 = 3;

pub(crate) fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .connect_timeout(Duration::from_secs(10))
            // Entre fragmentos, no en total: un modelo que razona puede callar varios minutos.
            .read_timeout(Duration::from_secs(300))
            // Una API no redirige; seguirla podría llevar la clave a otro servidor.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("cliente HTTP")
    })
}

/// Envía la petición; reintenta los fallos pasajeros, que llegan antes de generar nada.
pub(crate) async fn send(request: RequestBuilder) -> Result<Response, ProviderError> {
    let mut attempt = 1;
    loop {
        let this = request
            .try_clone()
            .ok_or_else(|| ProviderError::Other("Petición no repetible".into()))?;
        let response = this
            .send()
            .await
            .map_err(|e| ProviderError::Other(format!("No se pudo conectar: {}", root_cause(&e))))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().await.unwrap_or_default();
        let transient = status.is_server_error()
            || (status == StatusCode::TOO_MANY_REQUESTS && !body.contains("insufficient_quota"));
        if !transient || attempt == ATTEMPTS {
            return Err(status_error(status, &body));
        }
        tokio::time::sleep(Duration::from_secs(u64::from(attempt) * 2)).await;
        attempt += 1;
    }
}

pub(crate) fn status_error(status: StatusCode, body: &str) -> ProviderError {
    let parsed: Value = serde_json::from_str(body).unwrap_or_default();
    // Gemini envuelve a veces el error en una lista.
    let detail = error_message(parsed.get(0).unwrap_or(&parsed))
        .unwrap_or_else(|| body.chars().take(300).collect());
    let text = format!("{} ({})", detail.trim(), status.as_u16());
    // Gemini responde 400 a una clave no válida.
    let bad_key = status == StatusCode::BAD_REQUEST && detail.to_lowercase().contains("api key");
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ProviderError::Auth(text),
        _ if bad_key => ProviderError::Auth(text),
        StatusCode::TOO_MANY_REQUESTS => ProviderError::RateLimit(text),
        _ => ProviderError::Other(text),
    }
}

/// Mensaje de `{"error": {"message": …}}`, `{"error": "…"}` o `{"message": "…"}`.
pub(crate) fn error_message(value: &Value) -> Option<String> {
    let error = &value["error"];
    error["message"].as_str().or(error.as_str()).or(value["message"].as_str()).map(Into::into)
}

/// `reqwest` deja el motivo útil (DNS, conexión rechazada…) en la causa más interna.
pub(crate) fn root_cause(e: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = e;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

/// Eventos SSE ya interpretados como JSON. Termina en `[DONE]` o al cerrarse la conexión.
pub(crate) fn events(response: Response) -> impl Stream<Item = Result<Value, ProviderError>> + Send + Unpin {
    let stream = response
        .bytes_stream()
        .eventsource()
        .take_while(|e| std::future::ready(!matches!(e, Ok(e) if e.data.trim() == "[DONE]")))
        .map(|e| {
            let event = e.map_err(|e| ProviderError::Other(format!("Se cortó la respuesta: {e}")))?;
            serde_json::from_str(&event.data)
                .map_err(|e| ProviderError::Other(format!("Respuesta no reconocida: {e}")))
        });
    Box::pin(stream)
}

pub(crate) async fn json(response: Response) -> Result<Value, ProviderError> {
    response.json().await.map_err(|e| ProviderError::Other(format!("Respuesta no reconocida: {}", root_cause(&e))))
}

/// Texto y citas de una respuesta con búsqueda. OpenAI y Gemini comparten forma: elementos con
/// `content[].text` y `annotations[]` de tipo `url_citation`.
pub(crate) fn cited_answer(items: &Value, item_type: &str, text_type: &str) -> SearchAnswer {
    let mut answer = SearchAnswer::default();
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    for item in list(items).iter().filter(|i| i["type"] == item_type) {
        for part in list(&item["content"]).iter().filter(|p| p["type"] == text_type) {
            answer.text.push_str(part["text"].as_str().unwrap_or_default());
            for cite in list(&part["annotations"]).iter().filter(|a| a["type"] == "url_citation") {
                answer.add_source(
                    cite["url"].as_str().unwrap_or_default(),
                    cite["title"].as_str().unwrap_or_default(),
                );
            }
        }
    }
    answer
}

/// Argumentos de una herramienta. Si no son JSON se dejan como texto: el agente se lo dirá al modelo.
pub(crate) fn arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Default::default());
    }
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.into()))
}

/// Estas API no tienen un campo para marcar que una herramienta falló.
pub(crate) fn tool_output(content: &str, is_error: bool) -> String {
    if is_error { format!("[error] {content}") } else { content.to_string() }
}
