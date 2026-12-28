//! Búsqueda en internet a través del propio proveedor del modelo, con la misma cuenta.

use super::{parse, text, Tool, ToolContext, ToolOutput, ToolSpec};
use crate::permission::Risk;
use crate::provider::{Provider, SearchAnswer, Source};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub const WEB_SEARCH: &str = "web_search";
const SOURCES: &str = "\n\nFuentes:\n";

/// `None` si el proveedor no ofrece búsqueda.
pub fn web_search(provider: Arc<dyn Provider>) -> Option<Arc<dyn Tool>> {
    provider.can_search().then(|| Arc::new(WebSearch(provider)) as Arc<dyn Tool>)
}

struct WebSearch(Arc<dyn Provider>);

#[derive(Deserialize)]
struct SearchInput {
    query: String,
}

#[async_trait]
impl Tool for WebSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: WEB_SEARCH.into(),
            description: "Busca en internet y devuelve una respuesta actual con sus fuentes. Úsala para todo lo \
                          que cambia con el tiempo (clima, noticias, precios, horarios, versiones) o que no \
                          sepas con seguridad. No incluyas en la consulta datos privados del usuario ni de sus \
                          archivos."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Pregunta completa, con lugar y fecha si importan" }
                },
                "required": ["query"]
            }),
        }
    }
    /// La consulta solo llega al proveedor, que ya recibe toda la conversación.
    fn risk(&self, _: &Value, _: &ToolContext) -> Risk {
        Risk::Read
    }
    fn summary(&self, input: &Value) -> String {
        format!("Buscar en internet: {}", text(input, "query"))
    }
    async fn run(&self, input: Value, _: &ToolContext) -> ToolOutput {
        let query = match parse::<SearchInput>(input) {
            Ok(i) if !i.query.trim().is_empty() => i.query,
            Ok(_) => return ToolOutput::error("La consulta está vacía"),
            Err(e) => return ToolOutput::error(e),
        };
        match self.0.search(&query).await {
            Ok(answer) if !answer.text.trim().is_empty() => ToolOutput::ok(format_answer(&answer)),
            Ok(_) => ToolOutput::error("La búsqueda no devolvió nada; prueba con otra consulta"),
            Err(e) => ToolOutput::error(format!("No se pudo buscar: {e}")),
        }
    }
}

fn format_answer(answer: &SearchAnswer) -> String {
    let mut out = answer.text.trim().to_string();
    if !answer.sources.is_empty() {
        out.push_str(SOURCES);
        for s in &answer.sources {
            let title = s.title.split_whitespace().collect::<Vec<_>>().join(" ");
            out.push_str(&format!("{} {title}\n", s.url));
        }
    }
    out
}

/// Fuentes de un resultado de `web_search`, para enseñarlas junto a la respuesta.
pub fn sources_in(output: &str) -> Vec<Source> {
    let Some((_, list)) = output.rsplit_once(SOURCES) else { return Vec::new() };
    list.lines()
        .filter_map(|line| {
            let (url, title) = line.split_once(' ').unwrap_or((line, ""));
            let web = url.starts_with("https://") || url.starts_with("http://");
            web.then(|| Source { url: url.into(), title: if title.is_empty() { url } else { title }.into() })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_survive_the_round_trip() {
        let mut answer = SearchAnswer { text: "12 °C".into(), ..Default::default() };
        answer.add_source("https://a.cl/x", "El\ntiempo");
        answer.add_source("https://a.cl/x", "repetida");
        answer.add_source("javascript:alert(1)", "mala");
        answer.add_source("https://b.cl/", "");
        let found = sources_in(&format_answer(&answer));
        let pairs: Vec<_> = found.iter().map(|s| (s.url.as_str(), s.title.as_str())).collect();
        assert_eq!(pairs, [("https://a.cl/x", "El tiempo"), ("https://b.cl/", "https://b.cl/")]);
        assert!(sources_in("sin fuentes").is_empty());
    }
}
