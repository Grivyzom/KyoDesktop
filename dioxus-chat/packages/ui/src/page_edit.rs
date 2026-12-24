//! Lógica de edición de páginas de Kyō, sin UI.
//!
//! - Páginas markdown: se editan como texto y se guardan enteras (`PUT ... {content}`).
//! - Páginas de bloques (JSON del editor web): cada bloque de texto se edita por separado y
//!   al guardar solo viajan los bloques cambiados (`PATCH .../blocks`). Los bloques que el
//!   escritorio no sabe editar (tablas, bases de datos, lienzos, ...) nunca se reescriben, así
//!   que el formato de bloques queda intacto.
//!
//! El texto de los bloques es HTML inline (`<strong>`, `<code>`, `<a>`). Para editarlo se
//! convierte a una sintaxis mínima tipo markdown (`**`, `*`, `` ` ``, `[t](url)`) y de vuelta
//! a HTML escapado al guardar; un bloque que no se tocó conserva su HTML original byte a byte.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};

use crate::markdown::page_content_to_html;

/// Formato del `content` de una página.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageFormat {
    Markdown,
    Blocks,
}

pub fn page_format(content: &str) -> PageFormat {
    if parse_blocks(content).is_some() {
        PageFormat::Blocks
    } else {
        PageFormat::Markdown
    }
}

/// Parsea el arreglo JSON de bloques con el mismo orden que usa Kyō Web (los bloques
/// heredados del lienzo con `x`/`y` se ordenan por posición).
pub fn parse_blocks(content: &str) -> Option<Vec<Value>> {
    let trimmed = content.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let mut blocks: Vec<Value> = serde_json::from_str::<Vec<Value>>(trimmed)
        .ok()?
        .into_iter()
        .filter(Value::is_object)
        .collect();
    let positioned = blocks.iter().any(|b| b.get("y").map(Value::is_number).unwrap_or(false) || b.get("x").is_some());
    if positioned {
        let pos = |b: &Value, k: &str| b.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        blocks.sort_by(|a, b| {
            pos(a, "y").total_cmp(&pos(b, "y")).then_with(|| pos(a, "x").total_cmp(&pos(b, "x")))
        });
    }
    Some(blocks)
}

/// Bloque en edición.
#[derive(Clone, Debug, PartialEq)]
pub struct EditBlock {
    pub id: String,
    pub kind: String,
    /// `false` para bloques que solo se muestran (se conservan tal cual).
    pub editable: bool,
    /// Bloque original del servidor; `None` si se creó en el escritorio.
    pub original: Option<Value>,
    /// Texto del editor al empezar; si `text` no cambia, el bloque no se envía.
    pub initial: String,
    pub text: String,
    /// HTML seguro para mostrar bloques no editables.
    pub preview_html: String,
}

impl EditBlock {
    pub fn is_dirty(&self) -> bool {
        self.original.is_none() || self.text != self.initial
    }

    /// Filas sugeridas para el `textarea`.
    pub fn rows(&self) -> usize {
        let lines = self.text.lines().count().max(1);
        let wrapped = self.text.chars().count() / 90;
        (lines + wrapped).clamp(1, 30)
    }
}

const EDITABLE_KINDS: [&str; 6] = ["paragraph", "heading", "quote", "callout", "code", "list"];

/// Prepara los bloques del servidor para editar. Un bloque sin `id` no se puede direccionar
/// con `PATCH`, así que queda como solo lectura.
pub fn to_edit_blocks(blocks: &[Value]) -> Vec<EditBlock> {
    blocks
        .iter()
        .map(|b| {
            let id = b.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
            let kind = b.get("kind").and_then(Value::as_str).unwrap_or("paragraph").to_string();
            let text = if id.is_empty() { None } else { editor_text(b) };
            let editable = text.is_some();
            let text = text.unwrap_or_default();
            let preview_html = if editable {
                String::new()
            } else {
                page_content_to_html(&Value::Array(vec![b.clone()]).to_string())
            };
            EditBlock { id, kind, editable, original: Some(b.clone()), initial: text.clone(), text, preview_html }
        })
        .collect()
}

/// Párrafo nuevo creado en el escritorio.
pub fn new_paragraph() -> EditBlock {
    EditBlock {
        id: new_block_id(),
        kind: "paragraph".into(),
        editable: true,
        original: None,
        initial: String::new(),
        text: String::new(),
        preview_html: String::new(),
    }
}

/// Texto editable de un bloque, o `None` si el escritorio no sabe editar ese tipo.
fn editor_text(block: &Value) -> Option<String> {
    let kind = block.get("kind").and_then(Value::as_str).unwrap_or("paragraph");
    if !EDITABLE_KINDS.contains(&kind) {
        return None;
    }
    let s = |k: &str| block.get(k).and_then(Value::as_str).unwrap_or_default();
    Some(match kind {
        "code" => s("code").to_string(),
        "heading" => html_to_editor(s("text"), false),
        "list" => {
            let todo = block.get("listStyle").and_then(Value::as_str) == Some("todo");
            let done = block.get("done").and_then(Value::as_array);
            let items = block.get("items").and_then(Value::as_array)?;
            if items.iter().any(|i| !i.is_string()) {
                return None;
            }
            items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let text = html_to_editor(item.as_str().unwrap_or_default(), false);
                    if todo {
                        let checked = done.and_then(|d| d.get(i)).and_then(Value::as_bool).unwrap_or(false);
                        format!("{} {text}", if checked { "[x]" } else { "[ ]" })
                    } else {
                        text
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => html_to_editor(s("text"), true),
    })
}

/// Aplica el texto editado sobre el bloque original, conservando el resto de sus campos.
fn apply_editor_text(block: &EditBlock, now_ms: i64) -> Value {
    let mut obj: Map<String, Value> = match &block.original {
        Some(Value::Object(o)) => o.clone(),
        _ => {
            let mut o = Map::new();
            o.insert("id".into(), json!(block.id));
            o.insert("kind".into(), json!(block.kind));
            o
        }
    };
    match block.kind.as_str() {
        "code" => {
            obj.insert("code".into(), json!(block.text));
        }
        "heading" => {
            obj.insert("text".into(), json!(editor_to_html(&single_line(&block.text))));
        }
        "list" => {
            let todo = obj.get("listStyle").and_then(Value::as_str) == Some("todo");
            let mut items = Vec::new();
            let mut done = Vec::new();
            for line in block.text.lines() {
                let (checked, text) = if todo { split_todo(line) } else { (false, line) };
                items.push(json!(editor_to_html(text)));
                done.push(json!(checked));
            }
            if items.is_empty() {
                items.push(json!(""));
                done.push(json!(false));
            }
            if todo || obj.contains_key("done") {
                obj.insert("done".into(), Value::Array(done));
            }
            obj.insert("items".into(), Value::Array(items));
        }
        _ => {
            obj.insert("text".into(), json!(editor_to_html(&block.text)));
        }
    }
    obj.insert("updated_at".into(), json!(now_ms));
    Value::Object(obj)
}

fn split_todo(line: &str) -> (bool, &str) {
    let t = line.trim_start();
    for (prefix, checked) in [("[x]", true), ("[X]", true), ("[ ]", false), ("[]", false)] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return (checked, rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    (false, line)
}

fn single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cambios a enviar en `PATCH .../blocks`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BlockChanges {
    pub blocks: Vec<Value>,
    pub deleted: Vec<String>,
    pub order: Vec<String>,
}

impl BlockChanges {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.deleted.is_empty()
    }
}

/// Calcula los cambios de la edición. `remote_order` es el orden actual del servidor: los
/// bloques que otra persona agregó se conservan y los nuevos locales se insertan tras su
/// vecino anterior.
pub fn diff_blocks(edited: &[EditBlock], deleted: &[String], remote_order: &[String], now_ms: i64) -> BlockChanges {
    let blocks = edited.iter().filter(|b| b.editable && b.is_dirty()).map(|b| apply_editor_text(b, now_ms)).collect();
    let local_order: Vec<String> = edited.iter().map(|b| b.id.clone()).collect();
    BlockChanges { blocks, deleted: deleted.to_vec(), order: rebase_order(remote_order, &local_order, deleted) }
}

/// Fusiona el orden local con el remoto: parte del remoto, quita los borrados y coloca cada
/// bloque local que falte justo después del bloque que lo precede en el orden local.
pub fn rebase_order(remote: &[String], local: &[String], deleted: &[String]) -> Vec<String> {
    let mut out: Vec<String> = remote.iter().filter(|id| !deleted.contains(id)).cloned().collect();
    for (i, id) in local.iter().enumerate() {
        if out.contains(id) {
            continue;
        }
        let anchor = local[..i].iter().rev().find_map(|prev| out.iter().position(|o| o == prev));
        let at = anchor.map(|p| p + 1).unwrap_or(0);
        out.insert(at, id.clone());
    }
    out
}

/// Aplica `changes` sobre el `content` remoto igual que Kyō Web (`applyBlockPatch`), para
/// mostrar el resultado sin esperar a recargar el espacio.
pub fn apply_changes(remote_content: &str, changes: &BlockChanges) -> String {
    let remote = parse_blocks(remote_content).unwrap_or_default();
    let id_of = |b: &Value| b.get("id").and_then(Value::as_str).map(str::to_string);
    let mut by_id: Vec<(Option<String>, Value)> = remote.into_iter().map(|b| (id_of(&b), b)).collect();
    by_id.retain(|(id, _)| id.as_ref().map(|id| !changes.deleted.contains(id)).unwrap_or(true));
    for block in &changes.blocks {
        let id = id_of(block);
        match by_id.iter_mut().find(|(bid, _)| bid.is_some() && *bid == id) {
            Some(slot) => slot.1 = block.clone(),
            None => by_id.push((id, block.clone())),
        }
    }
    let mut out = Vec::with_capacity(by_id.len());
    for id in &changes.order {
        if let Some(pos) = by_id.iter().position(|(bid, _)| bid.as_deref() == Some(id.as_str())) {
            out.push(by_id.remove(pos).1);
        }
    }
    out.extend(by_id.into_iter().map(|(_, b)| b));
    Value::Array(out).to_string()
}

/// Ids de bloques en el orden del `content` de una página.
pub fn block_ids(content: &str) -> Vec<String> {
    parse_blocks(content)
        .unwrap_or_default()
        .iter()
        .filter_map(|b| b.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// Id aleatorio de 10 caracteres, como los de Kyō Web.
pub fn new_block_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    let mut h = RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    let mut n = h.finish();
    (0..10)
        .map(|_| {
            let c = ALPHABET[(n & 63) as usize] as char;
            n >>= 6;
            c
        })
        .collect()
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ── HTML inline ↔ texto editable ────────────────────────────────────────────

/// Etiquetas sin atributos que se conservan literalmente al editar.
const PASSTHROUGH_TAGS: [&str; 6] = ["u", "s", "del", "mark", "sub", "sup"];

/// Convierte HTML inline del editor web a texto editable. `multiline`: `<br>` → salto de
/// línea (en títulos e ítems de lista se vuelve espacio).
pub fn html_to_editor(html: &str, multiline: bool) -> String {
    let mut out = String::with_capacity(html.len());
    let mut links: Vec<Option<String>> = Vec::new();
    let mut in_code = false;
    let mut rest = html;
    while let Some(c) = rest.chars().next() {
        if c == '<' {
            if let Some(end) = rest.find('>') {
                let tag = &rest[1..end];
                rest = &rest[end + 1..];
                let closing = tag.starts_with('/');
                let body = tag.trim_start_matches('/').trim_end_matches('/').trim();
                let name = body.split(|c: char| c.is_whitespace()).next().unwrap_or("").to_ascii_lowercase();
                match name.as_str() {
                    "strong" | "b" => out.push_str("**"),
                    "em" | "i" => out.push('*'),
                    "code" => {
                        out.push('`');
                        in_code = !closing;
                    }
                    "br" => out.push(if multiline { '\n' } else { ' ' }),
                    "a" if closing => {
                        if let Some(Some(href)) = links.pop() {
                            out.push_str(&format!("]({href})"));
                        }
                    }
                    "a" => {
                        // Un enlace sin href seguro queda como texto plano.
                        let href = attr(body, "href").map(|h| decode_entities(&h)).filter(|h| is_safe_href(h));
                        if href.is_some() {
                            out.push('[');
                        }
                        links.push(href);
                    }
                    n if PASSTHROUGH_TAGS.contains(&n) && body.len() == n.len() => {
                        out.push_str(if closing { "</" } else { "<" });
                        out.push_str(n);
                        out.push('>');
                    }
                    _ => {}
                }
                continue;
            }
        }
        if c == '&' {
            if let Some(end) = rest[..rest.len().min(12)].find(';') {
                if let Some(decoded) = decode_entity(&rest[1..end]) {
                    push_text(&mut out, decoded, in_code);
                    rest = &rest[end + 1..];
                    continue;
                }
            }
        }
        push_text(&mut out, c, in_code);
        rest = &rest[c.len_utf8()..];
    }
    out
}

fn push_text(out: &mut String, c: char, in_code: bool) {
    if !in_code && matches!(c, '\\' | '*' | '`' | '[' | ']' | '<') {
        out.push('\\');
    }
    out.push(c);
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let start = lower.find(&format!("{name}="))? + name.len() + 1;
    let rest = &tag[start..];
    let quote = rest.chars().next()?;
    if quote == '"' || quote == '\'' {
        let inner = &rest[1..];
        Some(inner[..inner.find(quote)?].to_string())
    } else {
        Some(rest.split(|c: char| c.is_whitespace()).next()?.to_string())
    }
}

fn decode_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        n if n.starts_with("#x") || n.starts_with("#X") => char::from_u32(u32::from_str_radix(&n[2..], 16).ok()?)?,
        n if n.starts_with('#') => char::from_u32(n[1..].parse().ok()?)?,
        _ => return None,
    })
}

fn decode_entities(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == '&' {
            if let Some(end) = rest.find(';') {
                if let Some(d) = decode_entity(&rest[1..end]) {
                    out.push(d);
                    rest = &rest[end + 1..];
                    continue;
                }
            }
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

fn is_safe_href(href: &str) -> bool {
    let h = href.trim().to_ascii_lowercase();
    h.starts_with("https://") || h.starts_with("http://") || h.starts_with("mailto:")
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\u{a0}', "&nbsp;")
}

/// Convierte texto editable a HTML inline escapado (inversa de [`html_to_editor`]).
pub fn editor_to_html(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 16);
    inline_to_html(&chars, &mut out);
    out
}

fn inline_to_html(chars: &[char], out: &mut String) {
    let mut i = 0;
    let mut strong = false;
    let mut em = false;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' if i + 1 < chars.len() => {
                out.push_str(&escape_html(&chars[i + 1].to_string()));
                i += 2;
            }
            '`' => match find_unescaped(chars, i + 1, &['`']) {
                Some(end) => {
                    let code: String = chars[i + 1..end].iter().collect();
                    out.push_str(&format!("<code>{}</code>", escape_html(&code)));
                    i = end + 1;
                }
                None => {
                    out.push('`');
                    i += 1;
                }
            },
            '*' if chars.get(i + 1) == Some(&'*') && (strong || find_pair(chars, i + 2, true).is_some()) => {
                out.push_str(if strong { "</strong>" } else { "<strong>" });
                strong = !strong;
                i += 2;
            }
            '*' if em || find_pair(chars, i + 1, false).is_some() => {
                out.push_str(if em { "</em>" } else { "<em>" });
                em = !em;
                i += 1;
            }
            '[' => match parse_link(chars, i) {
                Some((label_end, url, next)) => {
                    out.push_str(&format!("<a href=\"{}\">", escape_html(&url).replace('"', "&quot;")));
                    inline_to_html(&chars[i + 1..label_end], out);
                    out.push_str("</a>");
                    i = next;
                }
                None => {
                    out.push('[');
                    i += 1;
                }
            },
            '<' => match passthrough_tag(chars, i) {
                Some((tag, next)) => {
                    out.push_str(&tag);
                    i = next;
                }
                None => {
                    out.push_str("&lt;");
                    i += 1;
                }
            },
            '\n' => {
                out.push_str("<br>");
                i += 1;
            }
            _ => {
                out.push_str(&escape_html(&c.to_string()));
                i += 1;
            }
        }
    }
    if em {
        out.push_str("</em>");
    }
    if strong {
        out.push_str("</strong>");
    }
}

fn find_unescaped(chars: &[char], from: usize, targets: &[char]) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if targets.contains(&chars[i]) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Busca el cierre de `**` (`double`) o `*` sin cruzar código.
fn find_pair(chars: &[char], from: usize, double: bool) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '`' => i = find_unescaped(chars, i + 1, &['`']).map(|e| e + 1).unwrap_or(i + 1),
            '*' => {
                let is_double = chars.get(i + 1) == Some(&'*');
                if double && is_double {
                    return Some(i);
                }
                if !double && !is_double {
                    return Some(i);
                }
                i += if is_double { 2 } else { 1 };
            }
            _ => i += 1,
        }
    }
    None
}

/// `[label](url)` con url segura → `(fin de label, url, índice siguiente)`.
fn parse_link(chars: &[char], start: usize) -> Option<(usize, String, usize)> {
    let close = find_unescaped(chars, start + 1, &[']'])?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let end = chars[close + 2..].iter().position(|&c| c == ')')? + close + 2;
    let url: String = chars[close + 2..end].iter().collect();
    if !is_safe_href(&url) || url.chars().any(char::is_whitespace) {
        return None;
    }
    Some((close, url, end + 1))
}

fn passthrough_tag(chars: &[char], start: usize) -> Option<(String, usize)> {
    let end = chars[start..].iter().take(8).position(|&c| c == '>')? + start;
    let inner: String = chars[start + 1..end].iter().collect();
    let name = inner.strip_prefix('/').unwrap_or(&inner);
    PASSTHROUGH_TAGS.contains(&name).then(|| (format!("<{inner}>"), end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_format() {
        assert_eq!(page_format("# hola"), PageFormat::Markdown);
        assert_eq!(page_format(""), PageFormat::Markdown);
        assert_eq!(page_format(r#"[{"id":"a","kind":"paragraph","text":"x"}]"#), PageFormat::Blocks);
        assert_eq!(page_format("[link](https://x) en markdown"), PageFormat::Markdown);
    }

    #[test]
    fn inline_html_round_trips() {
        let cases = [
            "plano",
            "El sistema es <strong>PowerPoint</strong> con <code>.pptx</code>",
            "ver <a href=\"https://kyo.dev/x\">docs</a> y <em>más</em>",
            "a &amp; b &lt;tag&gt; 2*3",
            "línea uno<br>línea dos",
            "<u>subrayado</u> y <mark>marca</mark>",
        ];
        for html in cases {
            let editor = html_to_editor(html, true);
            assert_eq!(editor_to_html(&editor), html, "editor text: {editor:?}");
        }
    }

    #[test]
    fn editor_syntax_to_html() {
        assert_eq!(html_to_editor("<strong>a</strong> <code>b*c</code>", true), "**a** `b*c`");
        assert_eq!(editor_to_html("**negrita** y *cursiva*"), "<strong>negrita</strong> y <em>cursiva</em>");
        assert_eq!(editor_to_html("<script>x</script>"), "&lt;script&gt;x&lt;/script&gt;");
        assert_eq!(editor_to_html("[x](javascript:alert(1))"), "[x](javascript:alert(1))");
        assert_eq!(editor_to_html("2 * 3 = 6"), "2 * 3 = 6");
        // Atributos desconocidos se descartan; los enlaces sin href seguro quedan como texto.
        assert_eq!(html_to_editor("<span style=\"color:red\">rojo</span>", true), "rojo");
        assert_eq!(html_to_editor("<a href=\"javascript:x\">t</a>", true), "t");
    }

    fn blocks() -> Vec<Value> {
        parse_blocks(
            r#"[{"id":"h1","kind":"heading","level":2,"text":"Título <strong>A</strong>"},
                {"id":"p1","kind":"paragraph","text":"uno"},
                {"id":"t1","kind":"table","rows":[["a"]]},
                {"id":"l1","kind":"list","listStyle":"todo","items":["x","<em>y</em>"],"done":[true,false]}]"#,
        )
        .unwrap()
    }

    #[test]
    fn untouched_blocks_are_not_sent() {
        let edit = to_edit_blocks(&blocks());
        assert!(!edit[2].editable, "las tablas no se editan");
        assert_eq!(edit[3].text, "[x] x\n[ ] *y*");
        let order: Vec<String> = edit.iter().map(|b| b.id.clone()).collect();
        let changes = diff_blocks(&edit, &[], &order, 1);
        assert!(changes.is_empty());
        assert_eq!(changes.order, order);
    }

    #[test]
    fn edited_blocks_keep_their_other_fields() {
        let mut edit = to_edit_blocks(&blocks());
        edit[0].text = "Nuevo **B**".into();
        edit[3].text = "[ ] x\n[x] z".into();
        let order: Vec<String> = edit.iter().map(|b| b.id.clone()).collect();
        let changes = diff_blocks(&edit, &[], &order, 42);
        assert_eq!(changes.blocks.len(), 2);
        let h = &changes.blocks[0];
        assert_eq!(h["level"], 2);
        assert_eq!(h["text"], "Nuevo <strong>B</strong>");
        assert_eq!(h["updated_at"], 42);
        let l = &changes.blocks[1];
        assert_eq!(l["items"], json!(["x", "z"]));
        assert_eq!(l["done"], json!([false, true]));
        assert_eq!(l["listStyle"], "todo");
    }

    #[test]
    fn new_and_deleted_blocks_merge_with_remote_order() {
        let mut edit = to_edit_blocks(&blocks());
        let mut p = new_paragraph();
        p.text = "nuevo".into();
        let new_id = p.id.clone();
        edit.insert(2, p);
        edit.retain(|b| b.id != "l1");
        // Mientras tanto alguien agregó "r1" al final en el servidor.
        let remote = vec!["h1".to_string(), "p1".into(), "t1".into(), "l1".into(), "r1".into()];
        let changes = diff_blocks(&edit, &["l1".to_string()], &remote, 7);
        assert_eq!(changes.blocks.len(), 1);
        assert_eq!(changes.blocks[0]["kind"], "paragraph");
        assert_eq!(changes.order, vec!["h1".to_string(), "p1".into(), new_id, "t1".into(), "r1".into()]);
        assert_eq!(changes.deleted, vec!["l1".to_string()]);

        let remote_content = r#"[{"id":"h1","kind":"heading","text":"T"},{"id":"p1","kind":"paragraph","text":"uno"},
            {"id":"t1","kind":"table"},{"id":"l1","kind":"list"},{"id":"r1","kind":"paragraph","text":"remoto"}]"#;
        let merged = apply_changes(remote_content, &changes);
        assert_eq!(block_ids(&merged), changes.order);
        assert!(merged.contains("remoto") && merged.contains("nuevo"));
    }

    #[test]
    fn block_ids_are_unique() {
        let a = new_block_id();
        let b = new_block_id();
        assert_eq!(a.len(), 10);
        assert_ne!(a, b);
    }
}
