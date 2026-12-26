//! Desensamblado x86/x64 y referencias cruzadas.

use super::image::{clip, demangle, Image};
use super::{on_path, read_binary, Analysis};
use crate::tools::{parse, text};
use crate::workspace::Workspace;
use iced_x86::{Decoder, DecoderOptions, FlowControl, Formatter, Instruction, IntelFormatter, Mnemonic, OpKind, Register};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

const DEFAULT_INSTRUCTIONS: usize = 150;
const MAX_INSTRUCTIONS: usize = 800;
const MAX_REFERENCES: usize = 200;

pub const DISASSEMBLE: Analysis = Analysis {
    name: "disassemble",
    description: "Desensambla código x86/x64 de un PE, ELF o Mach-O desde una dirección, un símbolo o el punto \
        de entrada, y para al final de la función. Anota llamadas a API, funciones y cadenas. No sirve \
        para .NET ni Java, que se descompilan con otros programas.",
    schema: || {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Binario, relativo a la carpeta de trabajo" },
                "at": { "type": "string", "description": "`0x…`, símbolo, `sub_…` o `entry` (por defecto)" },
                "count": { "type": "integer", "description": "Máximo de instrucciones (150; tope 800)" }
            },
            "required": ["path"]
        })
    },
    summary: |i| {
        let at = text(i, "at");
        format!("{} ({})", on_path("Desensamblar", i), if at.is_empty() { "entry" } else { at })
    },
    run: disassemble,
};

pub const XREFS: Analysis = Analysis {
    name: "find_references",
    description: "Encuentra qué código x86/x64 y qué punteros de datos usan una función, una API importada, una \
        dirección o un texto del binario. Úsala para llegar desde una cadena o una API hasta la lógica que \
        la utiliza. Indica `target` o `text`.",
    schema: || {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Binario, relativo a la carpeta de trabajo" },
                "target": { "type": "string", "description": "`0x…`, símbolo, `sub_…` o API importada, p. ej. `CreateFileW`" },
                "text": { "type": "string", "description": "Texto exacto contenido en el binario (UTF-8 o UTF-16)" }
            },
            "required": ["path"]
        })
    },
    summary: |i| {
        let what = [text(i, "target"), text(i, "text")].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
        format!("{} a «{what}»", on_path("Buscar referencias en", i))
    },
    run: references,
};

#[derive(Deserialize)]
struct DisasmInput {
    path: String,
    #[serde(default)]
    at: String,
    count: Option<usize>,
}

#[derive(Deserialize)]
struct RefsInput {
    path: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    text: String,
}

fn formatter() -> IntelFormatter {
    let mut f = IntelFormatter::new();
    let o = f.options_mut();
    o.set_hex_prefix("0x");
    o.set_hex_suffix("");
    o.set_uppercase_hex(false);
    o.set_branch_leading_zeros(false);
    o.set_space_after_operand_separator(true);
    f
}

/// Direcciones que una instrucción menciona de forma directa.
fn mentioned(i: &Instruction, bits: u32) -> impl Iterator<Item = u64> + '_ {
    (0..i.op_count()).filter_map(move |n| match i.op_kind(n) {
        OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64 => Some(i.near_branch_target()),
        OpKind::Memory if i.is_ip_rel_memory_operand() => Some(i.ip_rel_memory_address()),
        // Dirección absoluta, sola o como base de una tabla indexada.
        OpKind::Memory if i.memory_base() == Register::None || bits == 32 => Some(i.memory_displacement64()),
        OpKind::Immediate32 | OpKind::Immediate64 | OpKind::Immediate32to64 => Some(i.immediate(n)),
        _ => None,
    })
}

/// API a la que salta un trampolín de importación (`jmp [hueco]`, como los de la PLT).
fn import_stub<'i>(image: &'i Image<'_>, address: u64, bits: u32) -> Option<&'i String> {
    let code = image.bytes_at(address)?;
    Decoder::with_ip(bits, &code[..code.len().min(32)], address, DecoderOptions::NONE)
        .iter()
        .take(2)
        .find(|i| i.flow_control() == FlowControl::IndirectBranch)
        .and_then(|i| mentioned(&i, bits).find_map(|a| image.slots.get(&a)))
}

/// Texto que empieza en una dirección de datos.
fn text_at(image: &Image<'_>, address: u64) -> Option<String> {
    let section = image.section_at(address).filter(|s| !s.executable)?;
    let data = section.data.get((address - section.address) as usize..)?;
    let printable = |b: u8| matches!(b, 0x20..=0x7e | b'\t' | b'\n' | b'\r');
    let narrow: Vec<u8> = data.iter().copied().take(100).take_while(|b| printable(*b)).collect();
    if narrow.len() >= 4 {
        return Some(clip(&String::from_utf8_lossy(&narrow), 90));
    }
    let wide: Vec<u8> =
        data.chunks_exact(2).take(100).take_while(|c| c[1] == 0 && printable(c[0])).map(|c| c[0]).collect();
    (wide.len() >= 4).then(|| clip(&String::from_utf8_lossy(&wide), 90))
}

fn describe(image: &Image<'_>, i: &Instruction, bits: u32) -> Option<String> {
    mentioned(i, bits).find_map(|a| {
        if let Some(api) = image.slots.get(&a) {
            return Some(demangle(api));
        }
        let branch = matches!(i.op0_kind(), OpKind::NearBranch32 | OpKind::NearBranch64);
        if branch {
            if let Some(api) = import_stub(image, a, bits) {
                return Some(demangle(api));
            }
        }
        if let Some(name) = image.names.get(&a) {
            return Some(demangle(name));
        }
        if image.functions.binary_search_by_key(&a, |f| f.0).is_ok() {
            return Some(format!("sub_{a:x}"));
        }
        text_at(image, a).map(|t| format!("{t:?}"))
    })
}

fn disassemble(input: Value, ws: &Workspace, _: &AtomicBool) -> Result<String, String> {
    let input: DisasmInput = parse(input)?;
    let data = read_binary(&ws.resolve(&input.path)?)?;
    let image = Image::parse(&data)?;
    let bits = image.x86_bits()?;
    let start = image.locate(&input.at)?;
    let section = image.section_at(start).ok_or("La dirección no pertenece a ninguna sección")?;
    if !section.executable {
        return Err(format!("{start:#x} está en {}, que no es código; usa read_bytes", section.name));
    }
    let code = image.bytes_at(start).ok_or("Esa dirección no tiene contenido en el archivo")?;
    let function = image.function_at(start);
    let limit = input.count.unwrap_or(DEFAULT_INSTRUCTIONS).clamp(1, MAX_INSTRUCTIONS);

    let mut out = String::new();
    if image.dotnet {
        out.push_str("Aviso: es un ensamblado .NET; el código útil es IL y se descompila con ilspycmd.\n");
    }
    match function {
        Some((a, b)) => out.push_str(&format!("{} [{a:#x}, {b:#x}) en {}\n", image.function_name(a), section.name)),
        None => out.push_str(&format!("{} en {} (límites deducidos)\n", image.function_name(start), section.name)),
    }

    let mut format = formatter();
    let mut decoder = Decoder::with_ip(bits, code, start, DecoderOptions::NONE);
    let mut furthest = start;
    let mut shown = 0;
    while decoder.can_decode() {
        if shown == limit {
            out.push_str(&format!("[límite de {limit} instrucciones; sigue con at={:#x}]\n", decoder.ip()));
            break;
        }
        let i = decoder.decode();
        let mut asm = String::new();
        format.format(&i, &mut asm);
        out.push_str(&format!("{:x}  {asm}", i.ip()));
        if let Some(note) = describe(&image, &i, bits) {
            out.push_str(&format!("  ; {note}"));
        }
        out.push('\n');
        shown += 1;

        if let Some((_, end)) = function {
            if i.next_ip() >= end {
                break;
            }
            continue;
        }
        // Sin límites conocidos: acaba en un salto o retorno que ninguna rama anterior rebasa.
        if i.flow_control() == FlowControl::ConditionalBranch {
            furthest = furthest.max(i.near_branch_target());
        }
        let ends = matches!(
            i.flow_control(),
            FlowControl::Return | FlowControl::UnconditionalBranch | FlowControl::IndirectBranch
        ) || matches!(i.mnemonic(), Mnemonic::Int3 | Mnemonic::Ud2 | Mnemonic::Hlt);
        if ends && i.next_ip() > furthest {
            break;
        }
    }
    Ok(out)
}

fn references(input: Value, ws: &Workspace, stop: &AtomicBool) -> Result<String, String> {
    let input: RefsInput = parse(input)?;
    let data = read_binary(&ws.resolve(&input.path)?)?;
    let image = Image::parse(&data)?;
    let bits = image.x86_bits()?;

    let attempts = match (input.target.trim(), input.text.as_str()) {
        ("", "") => return Err("Indica `target` o `text`".into()),
        ("", text) => {
            let (exact, start) = occurrences(&image, text);
            if exact.is_empty() {
                return Err(format!("El texto «{text}» no aparece en ninguna sección"));
            }
            vec![("", exact), (" (inicio de la cadena que lo contiene)", start)]
        }
        (target, _) => {
            let api = target.rsplit('!').next().unwrap_or(target);
            let slots: BTreeSet<u64> = image
                .slots
                .iter()
                .filter(|(_, n)| *n == target || n.rsplit('!').next() == Some(api) || demangle(n) == target)
                .map(|(a, _)| *a)
                .collect();
            vec![("", if slots.is_empty() { BTreeSet::from([image.locate(target)?]) } else { slots })]
        }
    };
    let mut out = Vec::new();
    for (note, targets) in attempts.into_iter().filter(|a| !a.1.is_empty()) {
        let shown: Vec<String> = targets.iter().take(10).map(|a| format!("{a:#x}")).collect();
        out.push(format!("Buscado{note}: {}", shown.join(", ")));
        let found = users(&image, bits, targets, stop);
        if !found.is_empty() {
            out.extend(found);
            return Ok(out.join("\n"));
        }
    }
    out.push("Sin referencias directas (puede calcularse en ejecución).".into());
    Ok(out.join("\n"))
}

/// Código y datos que usan alguna de las direcciones.
fn users(image: &Image<'_>, bits: u32, mut targets: BTreeSet<u64>, stop: &AtomicBool) -> Vec<String> {
    // Los trampolines de importación se buscan primero: el código los llama a ellos, no al hueco.
    let is_stub = |i: &Instruction| {
        i.flow_control() == FlowControl::IndirectBranch && mentioned(i, bits).any(|a| targets.contains(&a))
    };
    let stubs: Vec<u64> = scan_code(image, bits, stop, is_stub, usize::MAX).iter().map(|i| i.ip()).collect();
    for ip in stubs {
        targets.insert(ip);
        // En la PLT con CET el trampolín empieza por `endbr64`.
        if image.bytes_at(ip.wrapping_sub(4)).is_some_and(|b| b.starts_with(&[0xf3, 0x0f, 0x1e, 0xfa])) {
            targets.insert(ip - 4);
        }
    }

    // Go, Rust y las tablas de C llegan a los datos a través de un puntero guardado.
    let width = bits as usize / 8;
    let mut pointers: Vec<(u64, &str)> = Vec::new();
    for s in image.sections.iter().filter(|s| !s.executable && s.address != 0) {
        for (n, c) in s.data.chunks_exact(width).enumerate() {
            let value = c.iter().rev().fold(0u64, |v, b| v << 8 | u64::from(*b));
            if value != 0 && targets.contains(&value) && pointers.len() < MAX_REFERENCES {
                pointers.push((s.address.wrapping_add((n * width) as u64), &s.name));
            }
        }
    }
    let through: BTreeSet<u64> = pointers.iter().map(|p| p.0).filter(|a| !targets.contains(a)).collect();

    // Sin tabla de funciones, se toma como inicio el destino de llamada anterior más cercano.
    let called: BTreeSet<u64> = if image.functions.is_empty() {
        scan_code(image, bits, stop, |i| i.is_call_near(), usize::MAX)
            .iter()
            .map(|i| i.near_branch_target())
            .filter(|a| image.section_at(*a).is_some_and(|s| s.executable))
            .collect()
    } else {
        BTreeSet::new()
    };

    let wanted = |i: &Instruction| mentioned(i, bits).any(|a| targets.contains(&a) || through.contains(&a));
    let hits = scan_code(image, bits, stop, wanted, MAX_REFERENCES + 1);
    let mut format = formatter();
    let mut out = Vec::new();
    for i in hits.iter().take(MAX_REFERENCES) {
        let mut asm = String::new();
        format.format(i, &mut asm);
        let place = match (image.function_at(i.ip()), called.range(..=i.ip()).next_back()) {
            (Some((a, _)), _) => format!("{} ({a:#x})", image.function_name(a)),
            (None, Some(a)) => format!("{} (inicio deducido)", image.function_name(*a)),
            (None, None) => "función desconocida".into(),
        };
        let direct = mentioned(i, bits).any(|a| targets.contains(&a));
        out.push(format!("{:#x}  {asm}  en {place}{}", i.ip(), if direct { "" } else { ", a través de un puntero" }));
    }
    if hits.len() > MAX_REFERENCES {
        out.push(format!("[mostradas las primeras {MAX_REFERENCES} referencias desde código]"));
    }
    out.extend(pointers.iter().map(|(a, section)| format!("{a:#x}  puntero en {section}")));
    out
}

/// Barrido lineal del código. Es aproximado: los datos mezclados con código pueden desalinearlo un poco.
fn scan_code(
    image: &Image<'_>,
    bits: u32,
    stop: &AtomicBool,
    wanted: impl Fn(&Instruction) -> bool,
    max: usize,
) -> Vec<Instruction> {
    let mut hits = Vec::new();
    let mut i = Instruction::default();
    for s in image.sections.iter().filter(|s| s.executable && s.address != 0) {
        let mut decoder = Decoder::with_ip(bits, s.data, s.address, DecoderOptions::NONE);
        let mut n = 0u32;
        while decoder.can_decode() && hits.len() < max {
            n = n.wrapping_add(1);
            if n.is_multiple_of(65_536) && stop.load(Ordering::Relaxed) {
                return hits;
            }
            decoder.decode_out(&mut i);
            if !i.is_invalid() && wanted(&i) {
                hits.push(i);
            }
        }
    }
    hits
}

/// Direcciones exactas del texto y, aparte, inicio de las cadenas que lo contienen.
fn occurrences(image: &Image<'_>, text: &str) -> (BTreeSet<u64>, BTreeSet<u64>) {
    let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let (mut exact, mut starts) = (BTreeSet::new(), BTreeSet::new());
    for (needle, step) in [(text.as_bytes(), 1usize), (&wide[..], 2)] {
        let Ok(re) = regex::bytes::RegexBuilder::new(&escape(needle)).unicode(false).build() else { continue };
        for s in image.sections.iter().filter(|s| s.address != 0) {
            for m in re.find_iter(s.data).take(200) {
                let mut start = m.start();
                exact.insert(s.address.wrapping_add(start as u64));
                let inside = |at: usize| match step {
                    1 => matches!(s.data[at], 0x20..=0x7e | 0x80..=0xf4),
                    _ => matches!(s.data[at], 0x20..=0x7e) && s.data[at + 1] == 0,
                };
                while start >= step && inside(start - step) {
                    start -= step;
                }
                if start != m.start() {
                    starts.insert(s.address.wrapping_add(start as u64));
                }
                // Las plantillas de `format!` de Rust anteponen un byte con la longitud del texto.
                if step == 1 && start > 0 && usize::from(s.data[start - 1]) >= needle.len() {
                    starts.insert(s.address.wrapping_add(start as u64 - 1));
                }
            }
        }
    }
    (exact, starts)
}

fn escape(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("\\x{b:02x}")).collect()
}
