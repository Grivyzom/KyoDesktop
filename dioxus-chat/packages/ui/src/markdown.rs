//! Render de solo lectura del contenido de páginas de Kyō.
//!
//! El backend guarda el cuerpo de una página como markdown o como arreglo JSON de bloques
//! del editor web (`paragraph`, `heading`, `list`, `table`, `code`, `image`, ...). Ambos se
//! normalizan a markdown y se convierten a HTML **saneado**: el HTML crudo se escapa y los
//! enlaces solo admiten `http(s)` y `mailto`, porque el contenido puede venir de
//! colaboradores y se inyecta en el webview.

use pulldown_cmark::{html, CowStr, Event, Options, Parser, Tag};
use serde_json::Value;

/// Convierte el `content` de una página a HTML seguro.
pub fn page_content_to_html(content: &str) -> String {
    let trimmed = content.trim_start();
    let markdown = if trimmed.starts_with('[') {
        match serde_json::from_str::<Vec<Value>>(trimmed) {
            Ok(blocks) => blocks_to_markdown(&blocks),
            Err(_) => content.to_string(),
        }
    } else {
        content.to_string()
    };
    markdown_to_safe_html(&markdown)
}

/// Normaliza bloques del editor web a markdown.
pub fn blocks_to_markdown(blocks: &[Value]) -> String {
    let mut out = String::new();
    for block in blocks {
        let kind = str_field(block, "kind");
        let text = str_field(block, "text");
        match kind {
            "heading" => {
                let level = block.get("level").and_then(Value::as_u64).unwrap_or(2).clamp(1, 6) as usize;
                out.push_str(&"#".repeat(level));
                out.push(' ');
                out.push_str(single_line(text).as_str());
            }
            "list" => {
                let style = str_field(block, "listStyle");
                let done = block.get("done");
                if let Some(items) = block.get("items").and_then(Value::as_array) {
                    for (i, item) in items.iter().enumerate() {
                        let item_text = item.as_str().map(str::to_string).unwrap_or_else(|| item.to_string());
                        let prefix = match style {
                            "ordered" | "numbered" | "number" => format!("{}. ", i + 1),
                            "todo" | "check" | "checklist" | "task" => {
                                let checked = match done {
                                    Some(Value::Array(a)) => a.get(i).and_then(Value::as_bool).unwrap_or(false),
                                    Some(Value::Bool(b)) => *b,
                                    _ => false,
                                };
                                if checked { "- [x] ".to_string() } else { "- [ ] ".to_string() }
                            }
                            _ => "- ".to_string(),
                        };
                        out.push_str(&prefix);
                        out.push_str(&single_line(&item_text));
                        out.push('\n');
                    }
                }
            }
            "quote" => {
                for line in text.lines() {
                    out.push_str("> ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
            "code" => {
                let lang = str_field(block, "lang");
                let code = str_field(block, "code");
                let fence = if code.contains("```") { "~~~~" } else { "```" };
                out.push_str(&format!("{fence}{lang}\n{code}\n{fence}"));
            }
            "divider" => out.push_str("---"),
            "table" => out.push_str(&table_to_markdown(block)),
            "image" => {
                let caption = [str_field(block, "caption"), str_field(block, "alt")]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .unwrap_or("Imagen");
                let src = str_field(block, "src");
                if src.starts_with("https://") {
                    out.push_str(&format!("![{}]({})", escape_inline(caption), src));
                } else {
                    // Imágenes en bóveda (`kyovault://`) requieren descarga autenticada.
                    out.push_str(&format!("> 🖼️ *Imagen en bóveda:* {}", escape_inline(caption)));
                }
            }
            "figma" => {
                let title = str_field(block, "figmaTitle");
                let url = str_field(block, "figmaUrl");
                out.push_str(&format!("> 🎨 *Diseño de Figma:* [{}]({})", escape_inline(if title.is_empty() { "Abrir en Figma" } else { title }), url));
            }
            "gantt" | "calendar" => {
                let label = if kind == "gantt" { "Carta Gantt" } else { "Calendario" };
                let title = if text.is_empty() { label } else { text };
                out.push_str(&format!("> 📅 *{}* — bloque interactivo, disponible en Kyō Web.", escape_inline(title)));
            }
            _ => out.push_str(text),
        }
        out.push_str("\n\n");
    }
    out
}

/// Convierte markdown a HTML escapando HTML crudo y neutralizando URLs peligrosas.
pub fn markdown_to_safe_html(markdown: &str) -> String {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);

    let events = Parser::new_ext(markdown, opts).map(|event| match event {
        Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
        Event::Start(Tag::Link { link_type, dest_url, title, id }) => Event::Start(Tag::Link {
            link_type,
            dest_url: safe_url(dest_url),
            title,
            id,
        }),
        Event::Start(Tag::Image { link_type, dest_url, title, id }) => Event::Start(Tag::Image {
            link_type,
            dest_url: safe_url(dest_url),
            title,
            id,
        }),
        other => other,
    });

    let mut html_out = String::with_capacity(markdown.len() * 3 / 2);
    html::push_html(&mut html_out, events);
    // Los enlaces se abren fuera de la app (navegador del sistema).
    html_out.replace("<a href=", "<a target=\"_blank\" rel=\"noopener noreferrer\" href=")
}

fn safe_url(url: CowStr<'_>) -> CowStr<'_> {
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:") {
        url
    } else {
        CowStr::Borrowed("#")
    }
}

fn table_to_markdown(block: &Value) -> String {
    let Some(rows) = block.get("rows").and_then(Value::as_array) else {
        return String::new();
    };
    let cells: Vec<Vec<String>> = rows
        .iter()
        .filter_map(Value::as_array)
        .map(|r| r.iter().map(|c| cell_text(c)).collect())
        .collect();
    let cols = cells.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return String::new();
    }
    let alignments: Vec<&str> = block
        .get("alignments")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| v.as_str().unwrap_or("left")).collect())
        .unwrap_or_default();

    let row_line = |row: &Vec<String>| {
        let mut line = String::from("|");
        for i in 0..cols {
            line.push(' ');
            line.push_str(row.get(i).map(String::as_str).unwrap_or(""));
            line.push_str(" |");
        }
        line
    };

    let mut out = row_line(&cells[0]);
    out.push_str("\n|");
    for i in 0..cols {
        out.push_str(match alignments.get(i).copied() {
            Some("center") => " :---: |",
            Some("right") => " ---: |",
            _ => " --- |",
        });
    }
    for row in cells.iter().skip(1) {
        out.push('\n');
        out.push_str(&row_line(row));
    }
    out
}

fn cell_text(cell: &Value) -> String {
    let raw = match cell {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Object(o) => o.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
        other => other.to_string(),
    };
    single_line(&raw).replace('|', "\\|")
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn single_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

fn escape_inline(s: &str) -> String {
    s.replace(['[', ']'], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_html_is_escaped() {
        let html = markdown_to_safe_html("hola <script>alert(1)</script> <img src=x onerror=y>");
        assert!(!html.contains("<script"));
        assert!(!html.contains("<img"));
    }

    #[test]
    fn javascript_links_are_neutralized() {
        let html = markdown_to_safe_html("[x](javascript:alert(1)) [y](https://kyo.broco.dev)");
        assert!(!html.contains("javascript:"));
        assert!(html.contains("href=\"https://kyo.broco.dev\""));
        assert!(html.contains("target=\"_blank\""));
    }

    #[test]
    fn json_blocks_render() {
        let content = r#"[{"kind":"heading","level":2,"text":"Título"},{"kind":"list","listStyle":"bullet","items":["a","b"]},{"kind":"table","rows":[["A","B"],["1","2"]]},{"kind":"image","src":"kyovault://v/f","caption":"Mapa"}]"#;
        let html = page_content_to_html(content);
        assert!(html.contains("<h2>Título</h2>"));
        assert!(html.contains("<li>a</li>"));
        assert!(html.contains("<table>"));
        assert!(html.contains("Imagen en bóveda"));
    }
}
