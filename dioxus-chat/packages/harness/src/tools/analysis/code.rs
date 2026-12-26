//! Resumen y esquema de código fuente.

use super::{on_path, pattern, Analysis};
use crate::tools::parse;
use crate::tools::search::{matcher, walk};
use crate::workspace::Workspace;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DEFINITIONS: usize = 400;

pub const OVERVIEW: Analysis = Analysis {
    name: "code_overview",
    description: "Resumen de un proyecto: lenguajes con archivos y líneas, archivos más largos, manifiestos y \
        marcas TODO/FIXME. Empieza por aquí para entender código que no conoces. Omite los mismos \
        archivos que list_files.",
    schema: || {
        json!({
            "type": "object",
            "properties": { "path": { "type": "string", "description": "Subcarpeta; por defecto, toda la carpeta" } }
        })
    },
    summary: |i| on_path("Resumir el código de", i),
    run: overview,
};

pub const OUTLINE: Analysis = Analysis {
    name: "code_outline",
    description: "Lista las definiciones (funciones, clases, tipos…) de un archivo o carpeta con su línea. Con `name` \
        encuentra dónde se define algo. Se basa en patrones, así que puede omitir formas poco habituales.",
    schema: || {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Archivo o subcarpeta; por defecto, toda la carpeta" },
                "glob": { "type": "string", "description": "Filtro de archivos, p. ej. `*.rs`" },
                "name": { "type": "string", "description": "Expresión regular que debe cumplir la línea de la definición" }
            }
        })
    },
    summary: |i| on_path("Ver definiciones de", i),
    run: outline,
};

#[derive(Deserialize)]
struct OverviewInput {
    #[serde(default)]
    path: String,
}

#[derive(Deserialize)]
struct OutlineInput {
    #[serde(default)]
    path: String,
    glob: Option<String>,
    name: Option<String>,
}

const RUST: &str = r#"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:default|const|async|unsafe|extern(?:\s+"[^"]*")?)\s+)*(?:fn|struct|enum|trait|union|mod|type|static|const|impl)\b|^\s*macro_rules!"#;
const JS: &str = r"^\s*(?:export\s+)?(?:default\s+)?(?:(?:declare|abstract|async)\s+)*(?:function\b|(?:class|interface|enum|namespace)\s+\w|type\s+\w+.*=)|^\s*(?:export\s+)?(?:const|let|var)\s+[\w$]+\s*(?::[^=]+)?=\s*(?:async\s*)?(?:function\b|\([^)]*\)\s*(?::[^=]+)?=>|[\w$]+\s*=>)|^\s+(?:(?:public|private|protected|static|async|readonly|override|get|set)\s+)*[\w$#]+\([^)]*\)\s*(?::\s*[^={]+)?\{\s*$";
const PYTHON: &str = r"^\s*(?:async\s+)?(?:def|class)\s+\w";
const GO: &str = r"^(?:func|type)\s";
const JVM: &str = r"^\s*(?:[\w@]+\s+)*(?:class|interface|@interface|enum|record|struct|object|namespace|fun)\s+[\w<`]|^\s+(?:(?:public|private|protected|internal|static|final|abstract|override|virtual|async|synchronized|default)\s+)+[\w<>\[\],.?\s]*\w\s*\(";
const C: &str = r"^(?:typedef\s+)?(?:class|struct|enum|union|namespace)\b[^;]*$|^#define\s+\w+\(|^[A-Za-z_][\w\s*&:<>,~]*\([^;]*$";
const PHP: &str = r"^\s*(?:(?:public|private|protected|static|final|abstract)\s+)*(?:function|class|interface|trait|enum)\s+\w";
const RUBY: &str = r"^\s*(?:def|class|module)\s+\w";
const LUA: &str = r"^\s*(?:local\s+)?function\b|^\s*[\w.]+\s*=\s*function\b";
const SHELL: &str = r"^\s*(?:function\s+)?[\w-]+\s*\(\)|^\s*(?i:function|filter)\s+[\w:-]+";
const SQL: &str = r"^\s*(?i:create)\s+(?i:or\s+replace\s+)?\w+";

/// Lenguaje, extensiones y patrón de definiciones (vacío si no tiene).
const LANGUAGES: [(&str, &[&str], &str); 24] = [
    ("Rust", &["rs"], RUST),
    ("TypeScript", &["ts", "tsx", "mts", "cts"], JS),
    ("JavaScript", &["js", "jsx", "mjs", "cjs"], JS),
    ("Vue", &["vue"], JS),
    ("Svelte", &["svelte"], JS),
    ("Python", &["py", "pyw"], PYTHON),
    ("Go", &["go"], GO),
    ("Java", &["java"], JVM),
    ("Kotlin", &["kt", "kts"], JVM),
    ("C#", &["cs"], JVM),
    ("C", &["c", "h"], C),
    ("C++", &["cpp", "cc", "cxx", "hpp", "hh"], C),
    ("PHP", &["php"], PHP),
    ("Ruby", &["rb"], RUBY),
    ("Lua", &["lua"], LUA),
    ("Shell", &["sh", "bash", "zsh"], SHELL),
    ("PowerShell", &["ps1", "psm1"], SHELL),
    ("SQL", &["sql"], SQL),
    ("HTML", &["html", "htm"], ""),
    ("CSS", &["css", "scss", "less"], ""),
    ("JSON", &["json"], ""),
    ("YAML", &["yml", "yaml"], ""),
    ("TOML", &["toml"], ""),
    ("Markdown", &["md"], ""),
];

const MANIFESTS: [&str; 16] = [
    "Cargo.toml", "package.json", "pyproject.toml", "requirements.txt", "go.mod", "pom.xml", "build.gradle",
    "build.gradle.kts", "CMakeLists.txt", "Makefile", "composer.json", "Gemfile", "Dockerfile", "docker-compose.yml",
    "Dioxus.toml", "tauri.conf.json",
];

/// Palabras que empiezan una línea parecida a una definición sin serlo.
const NOT_DEFINITIONS: [&str; 12] =
    ["if", "for", "while", "switch", "catch", "return", "else", "do", "throw", "new", "await", "with"];

fn language(file: &str) -> Option<(&'static str, &'static str)> {
    let ext = file.rsplit_once('.')?.1.to_lowercase();
    LANGUAGES.iter().find(|l| l.1.contains(&ext.as_str())).map(|l| (l.0, l.2))
}

fn overview(input: Value, ws: &Workspace, stop: &AtomicBool) -> Result<String, String> {
    let input: OverviewInput = parse(input)?;
    let base = ws.resolve(&input.path)?;
    if !base.is_dir() {
        return Err(format!("«{}» no es una carpeta", input.path));
    }
    let marks = Regex::new(r"\b(?:TODO|FIXME|HACK|XXX)\b").map_err(|e| e.to_string())?;
    let mut languages: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut longest: Vec<(usize, String)> = Vec::new();
    let (mut manifests, mut pending, mut others) = (Vec::new(), 0, 0);
    for (path, rel) in walk(ws, &base, None, stop) {
        let file = rel.rsplit('/').next().unwrap_or(&rel);
        if MANIFESTS.contains(&file) || file.ends_with(".sln") || file.ends_with(".csproj") {
            manifests.push(rel.clone());
        }
        let small = path.metadata().is_ok_and(|m| m.len() <= MAX_SOURCE_BYTES);
        let source = language(file).filter(|_| small).and_then(|l| Some((l, std::fs::read_to_string(&path).ok()?)));
        let Some(((name, definitions), content)) = source else {
            others += 1;
            continue;
        };
        let lines = content.lines().count();
        let entry = languages.entry(name).or_default();
        *entry = (entry.0 + 1, entry.1 + lines);
        if !definitions.is_empty() {
            pending += marks.find_iter(&content).count();
            longest.push((lines, rel));
        }
    }
    if languages.is_empty() {
        return Ok(format!("No hay código reconocible ({others} archivos de otros tipos)"));
    }
    let mut languages: Vec<_> = languages.into_iter().collect();
    languages.sort_by_key(|(_, (_, lines))| std::cmp::Reverse(*lines));
    longest.sort_by(|a, b| b.cmp(a));

    let mut out = vec!["Lenguajes:".to_string()];
    out.extend(languages.iter().map(|(l, (files, lines))| format!("- {l}: {files} archivos, {lines} líneas")));
    out.push(format!("- Otros archivos (binarios, muy grandes o de tipo desconocido): {others}"));
    if !manifests.is_empty() {
        let hidden = manifests.len().saturating_sub(40);
        manifests.truncate(40);
        out.push(format!("\nManifiestos:\n{}", manifests.join("\n")));
        if hidden > 0 {
            out.push(format!("[y {hidden} más]"));
        }
    }
    out.push("\nArchivos de código más largos:".into());
    out.extend(longest.iter().take(15).map(|(n, f)| format!("{n}  {f}")));
    out.push(format!("\nMarcas TODO/FIXME/HACK/XXX: {pending}"));
    Ok(out.join("\n"))
}

fn outline(input: Value, ws: &Workspace, stop: &AtomicBool) -> Result<String, String> {
    let input: OutlineInput = parse(input)?;
    let base = ws.resolve(&input.path)?;
    if !base.exists() {
        return Err(format!("No existe «{}»", input.path));
    }
    let name = pattern(input.name.as_deref())?;
    let mut compiled: BTreeMap<&str, Regex> = BTreeMap::new();
    let (mut out, mut found, mut readable) = (Vec::new(), 0, false);
    'files: for (path, rel) in walk(ws, &base, matcher(input.glob.as_deref())?, stop) {
        let Some((_, source)) = language(&rel).filter(|l| !l.1.is_empty()) else { continue };
        if path.metadata().map_or(true, |m| m.len() > MAX_SOURCE_BYTES) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else { continue };
        readable = true;
        if !compiled.contains_key(source) {
            compiled.insert(source, Regex::new(source).map_err(|e| e.to_string())?);
        }
        let re = &compiled[source];
        let mut titled = false;
        for (n, line) in content.lines().enumerate() {
            let first = line.trim_start().split(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or_default();
            if NOT_DEFINITIONS.contains(&first) || !re.is_match(line) || name.as_ref().is_some_and(|r| !r.is_match(line)) {
                continue;
            }
            if found == MAX_DEFINITIONS {
                out.push(format!("[más de {MAX_DEFINITIONS} definiciones; acota con path, glob o name]"));
                break 'files;
            }
            if !titled {
                out.push(format!("{rel}:"));
                titled = true;
            }
            // Conserva la sangría: muestra qué está dentro de qué.
            out.push(format!("{}\t{}", n + 1, super::image::clip(line.trim_end().trim_end_matches('{').trim_end(), 200)));
            found += 1;
        }
    }
    Ok(match (out.is_empty(), readable) {
        (false, _) => out.join("\n"),
        (true, true) => "Sin definiciones que coincidan".into(),
        (true, false) => "No hay código en un lenguaje reconocido".into(),
    })
}
