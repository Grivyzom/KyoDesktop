//! Credenciales que el usuario entrega a la app y nunca al modelo.
//!
//! El modelo solo dice dónde hay que iniciar sesión. La interfaz pide los datos, una herramienta los
//! envía a ese destino y se sueltan. Nada de este módulo se puede serializar, clonar ni imprimir.

use async_trait::async_trait;
use serde::Deserialize;
use zeroize::Zeroizing;

/// Texto secreto: se borra de la memoria al soltarlo.
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// Quita el secreto de `text`, también como lo escribirían JSON, HTML o un formulario.
    pub(crate) fn redact(&self, text: &str) -> String {
        let raw = self.expose();
        if raw.is_empty() {
            return text.to_string();
        }
        let json = Zeroizing::new(serde_json::Value::from(raw).to_string());
        let html = |quote: &str, apostrophe: &str| {
            let escaped = raw.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            Zeroizing::new(escaped.replace('"', quote).replace('\'', apostrophe))
        };
        let form = Zeroizing::new(url::form_urlencoded::byte_serialize(raw.as_bytes()).collect::<String>());
        let mut variants = vec![
            Zeroizing::new(raw.to_string()),
            Zeroizing::new(json[1..json.len() - 1].to_string()),
            html("&quot;", "&#39;"),
            html("&#34;", "&#x27;"),
            html("&quot;", "&#039;"),
            Zeroizing::new(form.replace('+', "%20")),
            form,
        ];
        // Primero las largas: una corta puede ser parte de otra.
        variants.sort_by_key(|v| std::cmp::Reverse(v.len()));
        variants.iter().fold(text.to_string(), |t, v| t.replace(v.as_str(), HIDDEN))
    }
}

pub(crate) const HIDDEN: &str = "[oculto]";

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(HIDDEN)
    }
}

/// Qué se pide. La etiqueta la pone la interfaz: el modelo no escribe texto en el formulario.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialKind {
    Username,
    Password,
    /// Código de un solo uso.
    Code,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialRequest {
    pub origin: String,
    /// Dirección exacta que recibirá los datos.
    pub url: String,
    pub fields: Vec<CredentialKind>,
}

/// Un valor por cada campo pedido.
#[derive(Debug)]
pub struct Credentials(pub Vec<(CredentialKind, Secret)>);

impl Credentials {
    pub(crate) fn get(&self, kind: CredentialKind) -> Option<&Secret> {
        self.0.iter().find(|(k, _)| *k == kind).map(|(_, s)| s)
    }

    /// El usuario no cuenta como secreto: las páginas lo muestran y puede ser tan corto como «1».
    pub(crate) fn redact(&self, text: &str) -> String {
        self.0
            .iter()
            .filter(|(k, _)| *k != CredentialKind::Username)
            .fold(text.to_string(), |t, (_, s)| s.redact(&t))
    }
}

#[async_trait]
pub trait CredentialPrompter: Send + Sync {
    /// `None` si el usuario prefiere no darlas. Soltar el futuro cierra la petición.
    async fn request(&self, request: CredentialRequest) -> Option<Credentials>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_every_encoding_and_never_prints() {
        let secret = Secret::new("a&\"b' ñ<".into());
        for echoed in [
            "a&\"b' ñ<",
            "a&\\\"b' ñ<",
            "a&amp;&quot;b&#39; ñ&lt;",
            "a&amp;&#34;b&#x27; ñ&lt;",
            "a%26%22b%27+%C3%B1%3C",
            "a%26%22b%27%20%C3%B1%3C",
        ] {
            assert_eq!(secret.redact(&format!("[{echoed}]")), "[[oculto]]", "{echoed}");
        }
        assert_eq!(Secret::new(String::new()).redact("hola"), "hola");
        let all = Credentials(vec![(CredentialKind::Password, secret)]);
        assert!(!format!("{all:?}").contains('ñ'));
    }
}
