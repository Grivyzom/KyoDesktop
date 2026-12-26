//! Ficha, cadenas, símbolos y bytes de un binario.

use super::image::{clip, demangle, is_java_class, Image};
use super::{number, on_path, pattern, read_binary, Analysis};
use crate::tools::{parse, text};
use crate::workspace::Workspace;
use object::Object;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_STRINGS: usize = 300;
const MAX_SYMBOLS: usize = 400;
const MAX_BYTES: usize = 4096;

pub const INSPECT: Analysis = Analysis {
    name: "inspect_binary",
    description: "Ficha de un archivo compilado o desconocido: formato, arquitectura, SHA-256, punto de entrada, \
        secciones con su entropía, protecciones, bibliotecas, compilador, indicios de empaquetado y \
        capacidades según las API que importa. Empieza por aquí al analizar software. No lo ejecuta.",
    schema: || {
        json!({
            "type": "object",
            "properties": { "path": { "type": "string", "description": "Archivo, relativo a la carpeta de trabajo" } },
            "required": ["path"]
        })
    },
    summary: |i| on_path("Inspeccionar", i),
    run: inspect,
};

pub const STRINGS: Analysis = Analysis {
    name: "binary_strings",
    description: "Extrae las cadenas de texto (UTF-8 y UTF-16) de cualquier archivo binario, con su posición y su \
        dirección. Usa `pattern` para ir a lo relevante: URL, rutas, mensajes de error, claves de registro.",
    schema: || {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Archivo, relativo a la carpeta de trabajo" },
                "pattern": { "type": "string", "description": "Expresión regular; no distingue mayúsculas" },
                "min_length": { "type": "integer", "description": "Longitud mínima (6)" },
                "offset": { "type": "string", "description": "Posición del archivo desde la que seguir, p. ej. `0x4000`" }
            },
            "required": ["path"]
        })
    },
    summary: |i| {
        let p = text(i, "pattern");
        let base = on_path("Extraer cadenas de", i);
        if p.is_empty() { base } else { format!("{base} («{p}»)") }
    },
    run: strings,
};

pub const SYMBOLS: Analysis = Analysis {
    name: "binary_symbols",
    description: "Lista importaciones, exportaciones, símbolos o funciones de un PE, ELF o Mach-O, con los nombres de \
        C++ y Rust ya legibles. `functions` incluye las que no tienen nombre (`sub_…`) cuando el formato las declara.",
    schema: || {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Binario, relativo a la carpeta de trabajo" },
                "kind": { "type": "string", "enum": ["imports", "exports", "symbols", "functions"] },
                "pattern": { "type": "string", "description": "Expresión regular; no distingue mayúsculas" },
                "skip": { "type": "integer", "description": "Resultados que saltar, para seguir una lista larga" }
            },
            "required": ["path", "kind"]
        })
    },
    summary: |i| format!("{} ({})", on_path("Listar símbolos de", i), text(i, "kind")),
    run: symbols,
};

pub const BYTES: Analysis = Analysis {
    name: "read_bytes",
    description: "Vuelca en hexadecimal y ASCII una parte de cualquier archivo. Indica `offset` (posición en el \
        archivo) o `address` (dirección en memoria de un ejecutable).",
    schema: || {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Archivo, relativo a la carpeta de trabajo" },
                "offset": { "type": "string", "description": "Posición, decimal o `0x…`; por defecto 0" },
                "address": { "type": "string", "description": "`0x…` o símbolo" },
                "length": { "type": "integer", "description": "Bytes (256; tope 4096)" }
            },
            "required": ["path"]
        })
    },
    summary: |i| on_path("Ver bytes de", i),
    run: bytes,
};

#[derive(Deserialize)]
struct PathInput {
    path: String,
}

#[derive(Deserialize)]
struct StringsInput {
    path: String,
    pattern: Option<String>,
    min_length: Option<usize>,
    offset: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Imports,
    Exports,
    Symbols,
    Functions,
}

#[derive(Deserialize)]
struct SymbolsInput {
    path: String,
    kind: Kind,
    pattern: Option<String>,
    #[serde(default)]
    skip: usize,
}

#[derive(Deserialize)]
struct BytesInput {
    path: String,
    offset: Option<String>,
    address: Option<String>,
    length: Option<usize>,
}

/// Bits por byte: cerca de 8 indica datos comprimidos o cifrados.
fn entropy(data: &[u8]) -> f64 {
    let mut counts = [0u64; 256];
    data.iter().for_each(|b| counts[usize::from(*b)] += 1);
    let total = data.len() as f64;
    counts.iter().filter(|c| **c > 0).map(|c| *c as f64 / total).map(|p| -p * p.log2()).sum::<f64>().abs()
}

fn contains(data: &[u8], needle: &str) -> bool {
    regex::bytes::Regex::new(&regex::escape(needle)).is_ok_and(|r| r.is_match(data))
}

/// Capacidad y principios de nombre de API que la sugieren.
const CAPABILITIES: [(&str, &[&str]); 9] = [
    ("Red", &["WSA", "socket", "connect", "getaddrinfo", "InternetOpen", "InternetConnect", "HttpSend", "WinHttp", "URLDownload", "curl_"]),
    ("Criptografía", &["BCrypt", "NCrypt", "Crypt", "EVP_", "SSL_", "AES_"]),
    ("Registro de Windows", &["RegOpen", "RegSet", "RegCreate", "RegQuery", "RegDelete"]),
    ("Crear procesos", &["CreateProcess", "ShellExecute", "WinExec", "execv", "execve", "execvp", "posix_spawn", "system", "fork"]),
    ("Memoria de otros procesos", &["OpenProcess", "ReadProcessMemory", "WriteProcessMemory", "VirtualAllocEx", "CreateRemoteThread", "NtUnmapViewOfSection", "QueueUserAPC", "process_vm_", "ptrace"]),
    ("Detección de depurador", &["IsDebuggerPresent", "CheckRemoteDebuggerPresent", "NtQueryInformationProcess", "OutputDebugString"]),
    ("Carga dinámica de código", &["LoadLibrary", "LdrLoadDll", "GetProcAddress", "dlopen", "dlsym"]),
    ("Teclado, pantalla o portapapeles", &["SetWindowsHook", "GetAsyncKeyState", "GetKeyState", "RegisterRawInput", "BitBlt", "GetClipboardData"]),
    ("Servicios y privilegios", &["CreateService", "StartService", "OpenSCManager", "AdjustTokenPrivileges", "setuid"]),
];

const PACKERS: [(&str, &str); 9] = [
    ("UPX", "UPX"), (".aspack", "ASPack"), (".vmp", "VMProtect"), (".themida", "Themida"), (".winlice", "WinLicense"),
    (".petite", "Petite"), (".MPRESS", "MPRESS"), (".enigma", "Enigma"), (".nsp", "NsPack"),
];

const TOOLCHAINS: [(&str, &str); 9] = [
    ("/rustc/", "Rust"), ("Go build ID:", "Go"), ("Go buildinf:", "Go"), ("GCC: (", "GCC"), ("clang version", "Clang"),
    ("PyInstaller", "Python empaquetado con PyInstaller"), ("_MEIPASS", "Python empaquetado con PyInstaller"),
    ("Nuitka", "Python compilado con Nuitka"), ("Electron", "posible aplicación Electron"),
];

fn inspect(input: Value, ws: &Workspace, _: &AtomicBool) -> Result<String, String> {
    use sha2::Digest;
    let input: PathInput = parse(input)?;
    let data = read_binary(&ws.resolve(&input.path)?)?;
    let hash: String = sha2::Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
    let mut out = vec![format!("Tamaño: {} bytes", data.len()), format!("SHA-256: {hash}")];

    if let Some(kind) = other_format(&data) {
        out.push(format!("Tipo: {kind}"));
        out.push(format!("Entropía: {:.2}", entropy(&data)));
        return Ok(out.join("\n"));
    }
    let image = match Image::parse(&data) {
        Ok(image) => image,
        Err(e) => {
            out.push(e);
            out.push(format!("Entropía: {:.2}", entropy(&data)));
            out.push(format!("Inicio:\n{}", hex_dump(&data[..data.len().min(64)], 0)));
            return Ok(out.join("\n"));
        }
    };

    let f = &image.file;
    out.push(format!("Formato: {:?} {:?}, {:?}, {} bits", f.format(), f.kind(), f.architecture(), if f.is_64() { 64 } else { 32 }));
    out.push(format!("Punto de entrada: {:#x}; base: {:#x}", image.entry, image.base));
    if let Ok(Some(pdb)) = f.pdb_info() {
        out.push(format!("PDB: {}", String::from_utf8_lossy(pdb.path())));
    }
    out.push(format!("Símbolos de depuración: {}", if f.has_debug_symbols() { "sí" } else { "no" }));
    out.extend(image.traits.iter().cloned());

    let mut made: Vec<&str> = TOOLCHAINS.iter().filter(|(mark, _)| contains(&data, mark)).map(|x| x.1).collect();
    made.dedup();
    if image.dotnet {
        made.insert(0, ".NET (descompílalo con `ilspycmd`; desensamblarlo no aporta)");
    }
    if !made.is_empty() {
        out.push(format!("Indicios de origen: {}", made.join(", ")));
    }

    out.push("\nSecciones (nombre, dirección, tamaño, permisos, entropía):".into());
    for s in &image.sections {
        out.push(format!(
            "{:<12} {:#x}  {}  {}{}  {:.2}",
            s.name, s.address, s.size,
            if s.executable { "X" } else { "-" }, if s.writable { "W" } else { "-" },
            entropy(s.data),
        ));
    }

    let mut signs: Vec<String> = PACKERS
        .iter()
        .filter(|(mark, _)| image.sections.iter().any(|s| s.name.starts_with(mark)))
        .map(|(_, name)| format!("secciones de {name}"))
        .collect();
    signs.extend(
        image.sections.iter().filter(|s| s.executable && s.data.len() > 4096 && entropy(s.data) > 7.2)
            .map(|s| format!("código comprimido o cifrado en {}", s.name)),
    );
    signs.extend(image.sections.iter().filter(|s| s.executable && s.writable).map(|s| format!("{} es ejecutable y escribible", s.name)));
    out.push(format!("\nIndicios de empaquetado: {}", if signs.is_empty() { "ninguno".into() } else { signs.join("; ") }));

    let mut libraries: BTreeMap<&str, usize> = BTreeMap::new();
    image.imports.iter().for_each(|(l, _)| *libraries.entry(l).or_default() += 1);
    let list: Vec<_> = libraries
        .iter()
        .map(|(l, n)| format!("{} ({n})", if l.is_empty() { "sin biblioteca declarada" } else { l }))
        .collect();
    out.push(format!("\nImportaciones: {}", if list.is_empty() { "ninguna".into() } else { list.join(", ") }));
    out.push(format!("Exportaciones: {}; funciones conocidas: {}", image.exports.len(), image.functions.len()));

    let mut able = Vec::new();
    for (what, prefixes) in CAPABILITIES {
        let mut apis: Vec<&str> = image
            .imports
            .iter()
            .map(|(_, n)| n.as_str())
            // Los nombres cortos y en minúscula de C deben coincidir enteros.
            .filter(|n| {
                *n != "OpenProcessToken"
                    && prefixes.iter().any(|p| {
                        if p.starts_with(char::is_uppercase) || p.ends_with('_') { n.starts_with(p) } else { n == p }
                    })
            })
            .collect();
        apis.sort_unstable();
        apis.dedup();
        if !apis.is_empty() {
            let rest = apis.len().saturating_sub(8);
            apis.truncate(8);
            able.push(format!("- {what}: {}{}", apis.join(", "), if rest > 0 { format!(" y {rest} más") } else { String::new() }));
        }
    }
    if !able.is_empty() {
        out.push(format!("\nCapacidades según sus importaciones (son indicios, no prueban que se usen):\n{}", able.join("\n")));
    }
    Ok(out.join("\n"))
}

/// Formatos frecuentes que no son ejecutables nativos, con la forma de seguir.
fn other_format(data: &[u8]) -> Option<String> {
    if is_java_class(data) {
        let version = u16::from_be_bytes([data[6], data[7]]);
        return Some(format!("clase de Java {} (versión {version}); usa `javap -c -p`", version.saturating_sub(44)));
    }
    let known: [(&[u8], &str); 11] = [
        (b"PK\x03\x04", "ZIP, o un formato basado en él (JAR, APK, DOCX…); lista su contenido con `tar -tf`. Un JAR se descompila con CFR o Vineflower y un APK con jadx"),
        (b"dex\n", "DEX de Android; se descompila con jadx"),
        (b"\0asm", "WebAssembly; se convierte a texto con wasm2wat"),
        (b"SQLite format 3\0", "base de datos SQLite"),
        (b"7z\xbc\xaf\x27\x1c", "archivo 7-Zip"),
        (b"Rar!", "archivo RAR"),
        (b"\x1f\x8b", "GZIP"),
        (b"%PDF", "PDF"),
        (b"\x89PNG", "imagen PNG"),
        (b"Microsoft C/C++ MSF 7.00", "base de datos de símbolos PDB"),
        (b"\xd0\xcf\x11\xe0", "documento OLE (MSI u Office antiguo)"),
    ];
    known.iter().find(|(magic, _)| data.starts_with(magic)).map(|(_, name)| name.to_string())
}

fn strings(input: Value, ws: &Workspace, stop: &AtomicBool) -> Result<String, String> {
    let input: StringsInput = parse(input)?;
    let data = read_binary(&ws.resolve(&input.path)?)?;
    let image = Image::parse(&data).ok();
    let filter = pattern(input.pattern.as_deref())?;
    let min = input.min_length.unwrap_or(6).clamp(3, 1000);
    let from = match input.offset.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => number(s).ok_or("`offset` no es un número")? as usize,
        None => 0,
    };
    let rest = data.get(from..).ok_or("`offset` está más allá del final del archivo")?;

    // UTF-16 primero: si no, cada carácter suelto parecería ruido. Incluye letras acentuadas.
    let re = regex::bytes::Regex::new(&format!(
        r"(?-u)(?P<wide>(?:[\t\x20-\x7e\xc0-\xfc]\x00){{{min},}})|(?:[\t\x20-\x7e]|\xc3[\x80-\xbf]){{{min},}}"
    ))
    .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for c in re.captures_iter(rest) {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let m = c.get(0).expect("el grupo 0 siempre existe");
        let wide = c.name("wide").is_some();
        let step = if wide { 2 } else { 1 };
        let value = if wide {
            m.as_bytes().chunks_exact(2).map(|c| char::from(c[0])).collect()
        } else {
            String::from_utf8_lossy(m.as_bytes()).into_owned()
        };
        // Rust y Go guardan los textos pegados: se muestra solo el entorno de cada coincidencia.
        let spans: Vec<(usize, usize)> = match &filter {
            Some(re) if value.len() > 300 => re.find_iter(&value).take(20).map(|m| (m.start().saturating_sub(80), m.end() + 160)).collect(),
            Some(re) if !re.is_match(&value) => continue,
            _ => vec![(0, value.len().min(300))],
        };
        let mut shown_to = 0;
        for (a, b) in spans {
            if a < shown_to {
                continue;
            }
            let (a, b) = (boundary(&value, a), boundary(&value, b));
            shown_to = b;
            // En UTF-16 la posición se cuenta por caracteres; en UTF-8, por bytes.
            let units = if wide { value[..a].chars().count() } else { a };
            let offset = (from + m.start() + units * step) as u64;
            if out.len() == MAX_STRINGS {
                out.push(format!("[más de {MAX_STRINGS}; afina `pattern` o sigue con offset={offset:#x}]"));
                return Ok(out.join("\n"));
            }
            let address = image.as_ref().and_then(|i| i.address_of_offset(offset)).map_or(String::new(), |a| format!(" @{a:#x}"));
            let cut = if b < value.len() { "…" } else { "" };
            out.push(format!("{offset:#x}{address}{}  {}{cut}", if wide { " u16" } else { "" }, &value[a..b]));
        }
    }
    Ok(if out.is_empty() { "Sin cadenas que coincidan".into() } else { out.join("\n") })
}

fn boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn symbols(input: Value, ws: &Workspace, _: &AtomicBool) -> Result<String, String> {
    let input: SymbolsInput = parse(input)?;
    let data = read_binary(&ws.resolve(&input.path)?)?;
    let image = Image::parse(&data)?;
    let filter = pattern(input.pattern.as_deref())?;
    let rows: Vec<String> = match input.kind {
        Kind::Imports => image
            .imports
            .iter()
            .map(|(l, n)| if l.is_empty() { demangle(n) } else { format!("{l}!{}", demangle(n)) })
            .collect(),
        Kind::Exports => image.exports.iter().map(|(a, n)| format!("{a:#x}  {}", demangle(n))).collect(),
        Kind::Symbols => image.names.iter().map(|(a, n)| format!("{a:#x}  {}", demangle(n))).collect(),
        Kind::Functions => image
            .functions
            .iter()
            .map(|(a, b)| format!("{a:#x}  {} bytes  {}", b - a, image.function_name(*a)))
            .collect(),
    };
    let found: Vec<String> = rows.into_iter().filter(|r| filter.as_ref().is_none_or(|f| f.is_match(r))).collect();
    if found.is_empty() {
        return Ok("Sin resultados".into());
    }
    let total = found.len();
    let mut out: Vec<String> = found.into_iter().skip(input.skip).take(MAX_SYMBOLS).collect();
    let next = input.skip.saturating_add(out.len());
    if next < total {
        out.push(format!("[{next} de {total}; afina `pattern` o sigue con skip={next}]"));
    }
    Ok(out.join("\n"))
}

fn bytes(input: Value, ws: &Workspace, _: &AtomicBool) -> Result<String, String> {
    let input: BytesInput = parse(input)?;
    let data = read_binary(&ws.resolve(&input.path)?)?;
    let length = input.length.unwrap_or(256).clamp(1, MAX_BYTES);
    if let Some(at) = input.address.as_deref().filter(|s| !s.is_empty()) {
        let image = Image::parse(&data)?;
        let address = image.locate(at)?;
        let part = image.bytes_at(address).ok_or("Esa dirección no tiene contenido en el archivo")?;
        return Ok(hex_dump(&part[..part.len().min(length)], address));
    }
    let offset = match input.offset.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => number(s).ok_or("`offset` no es un número")?,
        None => 0,
    };
    let part = data.get(offset as usize..).filter(|p| !p.is_empty()).ok_or("`offset` está más allá del final del archivo")?;
    Ok(hex_dump(&part[..part.len().min(length)], offset))
}

fn hex_dump(data: &[u8], start: u64) -> String {
    data.chunks(16)
        .enumerate()
        .map(|(n, row)| {
            let hex: Vec<String> = row.iter().map(|b| format!("{b:02x}")).collect();
            let ascii: String = row.iter().map(|b| if matches!(b, 0x20..=0x7e) { char::from(*b) } else { '.' }).collect();
            format!("{:08x}  {:<47}  {}", start.wrapping_add(n as u64 * 16), hex.join(" "), clip(&ascii, 16))
        })
        .collect::<Vec<_>>()
        .join("\n")
}
