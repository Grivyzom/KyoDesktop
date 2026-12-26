//! Proveedores disponibles y cómo conectarse a cada uno con la API key del usuario.

use crate::chat_completions::ChatCompletions;
use crate::claude::Claude;
use crate::http;
use crate::openai::OpenAi;
use crate::provider::{Provider, ProviderError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// Por defecto: las sesiones anteriores a los demás proveedores eran de Claude.
    #[default]
    Claude,
    OpenAi,
    Gemini,
    /// Cualquier servidor con el formato Chat Completions, en la dirección que indique el usuario.
    Compatible,
}

impl ProviderKind {
    pub const ALL: [Self; 4] = [Self::Gemini, Self::OpenAi, Self::Claude, Self::Compatible];

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::OpenAi => "openai",
            Self::Gemini => "gemini",
            Self::Compatible => "compatible",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::OpenAi => "OpenAI",
            Self::Gemini => "Google Gemini",
            Self::Compatible => "Servidor compatible",
        }
    }
}

/// Lo necesario para hablar con un proveedor. No implementa `Debug` para no exponer la clave.
#[derive(Clone, PartialEq)]
pub struct ProviderAccount {
    pub kind: ProviderKind,
    pub key: String,
    /// Solo se usa en [`ProviderKind::Compatible`].
    pub base_url: String,
}

impl ProviderAccount {
    fn endpoint(&self) -> Result<String, ProviderError> {
        Ok(match self.kind {
            ProviderKind::Claude => "https://api.anthropic.com/v1".into(),
            ProviderKind::OpenAi => "https://api.openai.com/v1".into(),
            ProviderKind::Gemini => "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            ProviderKind::Compatible => check_url(&self.base_url, !self.key.is_empty())?,
        })
    }

    pub fn connect(&self, model: &str) -> Result<Arc<dyn Provider>, ProviderError> {
        let url = self.endpoint()?;
        Ok(match self.kind {
            ProviderKind::Claude if self.key.is_empty() => Arc::new(Claude::from_env(model)?),
            ProviderKind::Claude => Arc::new(Claude::with_key(&self.key, model)?),
            ProviderKind::OpenAi => Arc::new(OpenAi::new(url, &self.key, model)),
            ProviderKind::Gemini | ProviderKind::Compatible => {
                Arc::new(ChatCompletions::new(self.kind.id(), url, &self.key, model))
            }
        })
    }

    /// Modelos de texto que ofrece la cuenta. También sirve para comprobar la clave.
    pub async fn models(&self) -> Result<Vec<String>, ProviderError> {
        let mut request = http::client()
            .get(format!("{}/models", self.endpoint()?))
            .timeout(Duration::from_secs(20));
        request = match self.kind {
            ProviderKind::Claude => request
                .header("x-api-key", &self.key)
                .header("anthropic-version", "2023-06-01")
                .query(&[("limit", "1000")]),
            _ if self.key.is_empty() => request,
            _ => request.bearer_auth(&self.key),
        };
        let list: Value = http::send(request)
            .await?
            .json()
            .await
            .map_err(|_| ProviderError::Other("El servidor no devolvió una lista de modelos".into()))?;
        Ok(model_ids(self.kind, &list))
    }
}

/// La clave solo viaja cifrada, salvo hacia el propio equipo.
fn check_url(raw: &str, has_key: bool) -> Result<String, ProviderError> {
    let bad = |m: &str| Err(ProviderError::Other(m.into()));
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return bad("La dirección del servidor no es válida (ejemplo: http://localhost:11434/v1)");
    };
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match url.scheme() {
        "https" => {}
        "http" if local || !has_key => {}
        "http" => return bad("Para enviar una API key a otro equipo, la dirección debe empezar por https://"),
        _ => return bad("La dirección debe empezar por https:// o http://"),
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

fn model_ids(kind: ProviderKind, list: &Value) -> Vec<String> {
    /// La lista de OpenAI y Google mezcla modelos que no conversan y no los distingue.
    const NOT_CHAT: [&str; 16] = [
        "embed", "tts", "image", "audio", "realtime", "transcribe", "whisper", "moderation", "dall-e", "sora",
        "veo", "imagen", "lyria", "-live", "aqa", "omni-",
    ];
    let mut models: Vec<(u64, String)> = list["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            Some((m["created"].as_u64().unwrap_or(0), id.strip_prefix("models/").unwrap_or(id).to_string()))
        })
        .filter(|(_, id)| {
            !matches!(kind, ProviderKind::OpenAi | ProviderKind::Gemini) || !NOT_CHAT.iter().any(|w| id.contains(w))
        })
        .collect();
    // Los más recientes primero; si no hay fecha se respeta el orden del servidor.
    models.sort_by_key(|(created, _)| std::cmp::Reverse(*created));
    models.into_iter().map(|(_, id)| id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_never_travel_in_clear() {
        assert!(check_url("http://ejemplo.com/v1", true).is_err());
        assert!(check_url("http://localhost.ejemplo.com/v1", true).is_err());
        assert!(check_url("ftp://localhost", false).is_err());
        assert_eq!(check_url(" http://localhost:11434/v1/ ", true).unwrap(), "http://localhost:11434/v1");
        assert!(check_url("http://[::1]:1234/v1", true).is_ok());
        assert!(check_url("https://ejemplo.com/v1", true).is_ok());
    }

    #[test]
    fn lists_only_chat_models() {
        let list = json!({ "data": [
            { "id": "models/viejo", "created": 1 },
            { "id": "models/text-embedding", "created": 3 },
            { "id": "nuevo", "created": 2 },
        ]});
        assert_eq!(model_ids(ProviderKind::Gemini, &list), ["nuevo", "viejo"]);
        assert_eq!(model_ids(ProviderKind::Compatible, &list).len(), 3);
    }
}
