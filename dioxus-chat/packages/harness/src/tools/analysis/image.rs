//! Vista común de un ejecutable PE, ELF o Mach-O.

use object::read::elf::{FileHeader, ProgramHeader};
use object::read::pe::{ImageNtHeaders, ImageOptionalHeader, ImageThunkData, PeFile};
use object::{
    elf, pe, Architecture, ExportTarget, File, FileKind, NameOrOrdinal, Object, ObjectKind, ObjectSection,
    ObjectSegment, ObjectSymbol, ObjectSymbolTable, RelocationTarget, SectionKind, LittleEndian as LE,
};
use std::collections::BTreeMap;

pub struct Section<'a> {
    pub name: String,
    pub address: u64,
    pub size: u64,
    pub file_offset: u64,
    pub data: &'a [u8],
    pub executable: bool,
    pub writable: bool,
}

pub struct Image<'a> {
    pub file: File<'a>,
    pub sections: Vec<Section<'a>>,
    /// Símbolos definidos y exportaciones, sin decodificar.
    pub names: BTreeMap<u64, String>,
    /// Huecos que el cargador rellena con la dirección de una función importada.
    pub slots: BTreeMap<u64, String>,
    /// `(biblioteca, función)`.
    pub imports: Vec<(String, String)>,
    pub exports: Vec<(u64, String)>,
    /// Funciones `[inicio, fin)` ordenadas, de los datos de excepción y de los símbolos con tamaño.
    pub functions: Vec<(u64, u64)>,
    /// Base de carga (solo PE; en los demás, 0).
    pub base: u64,
    pub entry: u64,
    /// Protecciones y particularidades del formato.
    pub traits: Vec<String>,
    pub dotnet: bool,
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

impl<'a> Image<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, String> {
        // `.class` de Java y Mach-O universal comparten la firma CAFEBABE.
        if matches!(FileKind::parse(data), Ok(FileKind::MachOFat32 | FileKind::MachOFat64)) {
            return Err(if is_java_class(data) {
                "Es una clase de Java: usa `javap -c -p` con run_command".into()
            } else {
                "Es un Mach-O universal: extrae antes una arquitectura con `lipo -thin`".into()
            });
        }
        let file = File::parse(data)
            .map_err(|e| format!("No es un ejecutable PE, ELF o Mach-O que se pueda analizar: {e}"))?;
        let is_pe = matches!(file, File::Pe32(_) | File::Pe64(_));

        let segments: Vec<_> =
            file.segments().map(|s| (s.address(), s.address().saturating_add(s.size()), s.permissions())).collect();
        let sections = file
            .sections()
            .map(|s| {
                let perms = segments.iter().find(|(a, b, _)| (*a..*b).contains(&s.address())).map(|x| x.2);
                Section {
                    name: lossy(s.name_bytes().unwrap_or_default()),
                    address: s.address(),
                    size: s.size(),
                    file_offset: s.file_range().map_or(0, |r| r.0),
                    data: s.data().unwrap_or_default(),
                    executable: s.kind() == SectionKind::Text || (is_pe && perms.is_some_and(|p| p.executable())),
                    // Mach-O declara el permiso máximo posible, no el que tendrá.
                    writable: match s.segment_name() {
                        Ok(Some(segment)) => segment.starts_with("__DATA"),
                        _ => perms.is_some_and(|p| p.writable()),
                    },
                }
            })
            .collect();

        let mut image = Image {
            sections,
            names: BTreeMap::new(),
            slots: BTreeMap::new(),
            imports: Vec::new(),
            exports: Vec::new(),
            functions: Vec::new(),
            base: 0,
            entry: file.entry(),
            traits: Vec::new(),
            dotnet: false,
            file,
        };
        // En Mach-O la entrada es relativa al segmento `__TEXT`.
        if matches!(image.file, File::MachO32(_) | File::MachO64(_)) && image.section_at(image.entry).is_none() {
            let text = image.file.segments().find(|s| matches!(s.name(), Ok(Some("__TEXT")))).map_or(0, |s| s.address());
            image.entry = image.entry.wrapping_add(text);
        }
        image.load_names();
        // El préstamo de `file` impide pasar `&mut image`: se calcula aparte y se copia.
        let extra = match &image.file {
            File::Pe32(f) => pe_extra(f, data),
            File::Pe64(f) => pe_extra(f, data),
            File::Elf32(f) => elf_extra(f.elf_program_headers(), f.endian(), f.elf_header(), &image),
            File::Elf64(f) => elf_extra(f.elf_program_headers(), f.endian(), f.elf_header(), &image),
            _ => Extra::default(),
        };
        image.base = extra.base;
        image.traits = extra.traits;
        image.dotnet = extra.dotnet;
        image.slots.extend(extra.slots);
        image.functions.extend(extra.functions);
        image.functions.sort_unstable();
        image.functions.dedup_by_key(|f| f.0);
        Ok(image)
    }

    fn load_names(&mut self) {
        if let Ok(imports) = self.file.imports() {
            for i in imports.flatten() {
                let name = match i.name() {
                    NameOrOrdinal::Name(n) => lossy(n),
                    NameOrOrdinal::Ordinal(n) => format!("#{n}"),
                };
                self.imports.push((lossy(i.library()), name));
            }
        }
        if let Ok(exports) = self.file.exports() {
            for e in exports.flatten() {
                let name = match e.name() {
                    NameOrOrdinal::Name(n) => lossy(n),
                    NameOrOrdinal::Ordinal(n) => format!("#{n}"),
                };
                let address = match e.target() {
                    ExportTarget::Address { address } => address,
                    _ => 0,
                };
                if address != 0 {
                    self.names.insert(address, name.clone());
                }
                self.exports.push((address, name));
            }
        }
        if self.file.kind() != ObjectKind::Relocatable {
            for s in self.file.symbols().chain(self.file.dynamic_symbols()) {
                let (address, name) = (s.address(), s.name_bytes().unwrap_or_default());
                if !s.is_definition() || address == 0 || name.is_empty() {
                    continue;
                }
                if s.kind() == object::SymbolKind::Text && s.size() > 0 {
                    self.functions.push((address, address.saturating_add(s.size())));
                }
                self.names.entry(address).or_insert_with(|| lossy(name));
            }
        }
        if let (Some(relocations), Some(table)) = (self.file.dynamic_relocations(), self.file.dynamic_symbol_table()) {
            for (address, r) in relocations {
                let RelocationTarget::Symbol(i) = r.target() else { continue };
                let Ok(symbol) = table.symbol_by_index(i) else { continue };
                if let Ok(name) = symbol.name_bytes() {
                    if symbol.is_undefined() && !name.is_empty() {
                        self.slots.insert(address, lossy(name));
                    }
                }
            }
        }
    }

    /// Bits de x86, o error si la arquitectura no se sabe desensamblar.
    pub fn x86_bits(&self) -> Result<u32, String> {
        if self.file.kind() == ObjectKind::Relocatable {
            return Err("Es un objeto sin enlazar: sus direcciones aún no son definitivas".into());
        }
        match self.file.architecture() {
            Architecture::X86_64 | Architecture::X86_64_X32 => Ok(64),
            Architecture::I386 => Ok(32),
            other => Err(format!("Solo se desensambla x86 y x64; este archivo es {other:?}")),
        }
    }

    pub fn section_at(&self, address: u64) -> Option<&Section<'a>> {
        self.sections
            .iter()
            .find(|s| s.address != 0 && address >= s.address && address - s.address < s.size.max(s.data.len() as u64))
    }

    /// Bytes desde `address` hasta el final de su sección.
    pub fn bytes_at(&self, address: u64) -> Option<&'a [u8]> {
        let s = self.section_at(address)?;
        s.data.get((address - s.address) as usize..).filter(|d| !d.is_empty())
    }

    pub fn address_of_offset(&self, offset: u64) -> Option<u64> {
        self.sections
            .iter()
            .find(|s| s.address != 0 && offset >= s.file_offset && offset - s.file_offset < s.data.len() as u64)
            .map(|s| s.address.wrapping_add(offset - s.file_offset))
    }

    pub fn function_at(&self, address: u64) -> Option<(u64, u64)> {
        let i = self.functions.partition_point(|f| f.0 <= address);
        self.functions[..i].last().copied().filter(|f| address < f.1)
    }

    pub fn function_name(&self, start: u64) -> String {
        self.names.get(&start).map_or_else(|| format!("sub_{start:x}"), |n| demangle(n))
    }

    /// Dirección de `entry`, `0x…`, `sub_…` o un símbolo.
    pub fn locate(&self, what: &str) -> Result<u64, String> {
        let what = what.trim();
        if what.is_empty() || what == "entry" {
            return Ok(self.entry);
        }
        let hex = what.strip_prefix("sub_").and_then(|h| u64::from_str_radix(h, 16).ok());
        if let Some(address) = hex.or_else(|| super::number(what)) {
            // En PE se admite también la dirección relativa a la base.
            let relative = self.base.wrapping_add(address);
            return if self.section_at(address).is_some() {
                Ok(address)
            } else if self.section_at(relative).is_some() {
                Ok(relative)
            } else {
                Err(format!("La dirección {address:#x} no pertenece a ninguna sección"))
            };
        }
        if let Some((a, _)) = self.names.iter().find(|(_, n)| *n == what || demangle(n) == what) {
            return Ok(*a);
        }
        let partial: Vec<_> =
            self.names.iter().map(|(a, n)| (*a, demangle(n))).filter(|(_, n)| n.contains(what)).take(20).collect();
        match partial.as_slice() {
            [] => Err(format!("No hay ningún símbolo «{what}»; búscalo con binary_symbols o usa una dirección")),
            [(a, _)] => Ok(*a),
            many => Err(format!(
                "«{what}» es ambiguo:\n{}",
                many.iter().map(|(a, n)| format!("{a:#x} {n}")).collect::<Vec<_>>().join("\n")
            )),
        }
    }
}

pub fn is_java_class(data: &[u8]) -> bool {
    // En Mach-O universal ese campo es el número de arquitecturas, siempre pequeño.
    data.starts_with(&[0xca, 0xfe, 0xba, 0xbe]) && data.get(6..8).is_some_and(|v| u16::from_be_bytes([v[0], v[1]]) >= 45)
}

#[derive(Default)]
struct Extra {
    base: u64,
    slots: Vec<(u64, String)>,
    functions: Vec<(u64, u64)>,
    traits: Vec<String>,
    dotnet: bool,
}

fn yes_no(label: &str, on: bool) -> String {
    format!("{label}: {}", if on { "sí" } else { "no" })
}

fn pe_extra<Pe: ImageNtHeaders>(f: &PeFile<'_, Pe>, data: &[u8]) -> Extra {
    let header = f.nt_headers().optional_header();
    let base = header.image_base();
    let mut out = Extra { base, ..Default::default() };

    let flags = header.dll_characteristics().0;
    let present = |i: usize| f.data_directory(i).is_some();
    out.dotnet = present(pe::IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR);
    out.traits = vec![
        yes_no("ASLR", flags & 0x40 != 0),
        yes_no("DEP/NX", flags & 0x100 != 0),
        yes_no("Control Flow Guard", flags & 0x4000 != 0),
        yes_no("Firma Authenticode incrustada (sin verificar)", present(pe::IMAGE_DIRECTORY_ENTRY_SECURITY)),
        yes_no("TLS (posible código antes del punto de entrada)", present(pe::IMAGE_DIRECTORY_ENTRY_TLS)),
        format!("Subsistema: {}", match header.subsystem().0 {
            1 => "nativo (controlador)",
            2 => "ventana (GUI)",
            3 => "consola",
            10..=13 => "EFI",
            _ => "otro",
        }),
        format!("Fecha de compilación declarada (Unix, puede ser falsa): {}", f.nt_headers().file_header().time_date_stamp.get(LE)),
    ];

    let width = if f.nt_headers().is_type_64() { 8 } else { 4 };
    let mut slot = |rva: u32, i: u64, library: &[u8], name: String| {
        out.slots.push((base.wrapping_add(u64::from(rva) + i * width), format!("{}!{name}", lossy(library))));
    };
    if let Ok(Some(table)) = f.import_table() {
        if let Ok(mut descriptors) = table.descriptors() {
            while let Ok(Some(d)) = descriptors.next() {
                let library = table.name(d.name.get(LE)).unwrap_or_default();
                // Algunos enlazadores solo rellenan la segunda tabla.
                let lookup = [d.original_first_thunk.get(LE), d.first_thunk.get(LE)].into_iter().find(|x| *x != 0);
                let Some(Ok(mut thunks)) = lookup.map(|l| table.thunks(l)) else { continue };
                let mut i = 0;
                while let Ok(Some(t)) = thunks.next::<Pe>() {
                    let name = if t.is_ordinal() {
                        format!("#{}", t.ordinal())
                    } else {
                        table.hint_name(t.address()).map(|(_, n)| lossy(n)).unwrap_or_default()
                    };
                    slot(d.first_thunk.get(LE), i, library, name);
                    i += 1;
                }
            }
        }
    }

    // Tabla de excepciones de x64: inicio, fin e información de cada función.
    if f.nt_headers().file_header().machine.get(LE) == pe::IMAGE_FILE_MACHINE_AMD64 {
        if let Some(Ok(table)) = f
            .data_directory(pe::IMAGE_DIRECTORY_ENTRY_EXCEPTION)
            .map(|d| d.data(data, &f.section_table()))
        {
            let word = |c: &[u8], i: usize| u64::from(u32::from_le_bytes([c[i], c[i + 1], c[i + 2], c[i + 3]]));
            out.functions = table
                .chunks_exact(12)
                .map(|c| (base.wrapping_add(word(c, 0)), base.wrapping_add(word(c, 4))))
                .filter(|(a, b)| *a > base && a < b)
                .collect();
        }
    }
    out
}

fn elf_extra<H: FileHeader>(segments: &[H::ProgramHeader], endian: H::Endian, header: &H, image: &Image<'_>) -> Extra {
    let find = |t: elf::ProgramType| segments.iter().find(|p| p.p_type(endian) == t);
    let has = |name: &str| image.imports.iter().any(|(_, n)| n == name) || image.names.values().any(|n| n == name);
    Extra {
        traits: vec![
            yes_no("Independiente de posición (PIE/PIC)", header.e_type(endian) == elf::ET_DYN),
            // Sin esa cabecera el núcleo asume pila ejecutable.
            yes_no("NX", find(elf::PT_GNU_STACK).is_some_and(|p| p.p_flags(endian).0 & 1 == 0)),
            yes_no("RELRO (parcial o completo)", find(elf::PT_GNU_RELRO).is_some()),
            yes_no("Canario de pila", has("__stack_chk_fail")),
            yes_no("Enlazado dinámico", find(elf::PT_INTERP).is_some() || !image.imports.is_empty()),
        ],
        ..Default::default()
    }
}

/// Nombre legible de un símbolo de Rust, C++ o MSVC.
pub fn demangle(name: &str) -> String {
    let nice = if let Ok(d) = rustc_demangle::try_demangle(name) {
        format!("{d:#}")
    } else if name.starts_with("_Z") || name.starts_with("__Z") {
        cpp_demangle::Symbol::new(name).ok().and_then(|s| s.demangle().ok()).unwrap_or_else(|| name.into())
    } else if name.starts_with('?') {
        msvc_demangler::demangle(name, msvc_demangler::DemangleFlags::llvm()).unwrap_or_else(|_| name.into())
    } else {
        name.into()
    };
    clip(&nice, 200)
}

pub fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.into(),
    }
}
