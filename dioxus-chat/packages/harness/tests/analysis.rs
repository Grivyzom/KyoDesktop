//! Análisis estático, probado contra este mismo ejecutable de pruebas.

use kyo_harness::*;
use serde_json::{json, Value};
use std::path::PathBuf;

struct Lab {
    dir: PathBuf,
    ctx: ToolContext,
}
impl Lab {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("kyo_analysis_{}_{name}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let ctx = ToolContext::new(Workspace::open(&dir).unwrap());
        Self { dir, ctx }
    }
    fn with_binary(name: &str) -> Self {
        let lab = Self::new(name);
        std::fs::copy(std::env::current_exe().unwrap(), lab.dir.join("app.bin")).unwrap();
        lab
    }
    fn write(&self, name: &str, content: impl AsRef<[u8]>) {
        std::fs::write(self.dir.join(name), content).unwrap();
    }
    async fn run(&self, tool: &str, input: Value) -> ToolOutput {
        ToolRegistry::local().get(tool).unwrap().run(input, &self.ctx).await
    }
    async fn ok(&self, tool: &str, input: Value) -> String {
        let out = self.run(tool, input).await;
        assert!(!out.is_error, "{tool}: {}", out.content);
        out.content
    }
}
impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const MARK: &str = "marca-unica-del-analisis-7391";

#[inline(never)]
fn uses_mark() -> &'static str {
    std::hint::black_box(MARK)
}

#[tokio::test]
async fn describes_an_executable() {
    let lab = Lab::with_binary("ficha");
    let card = lab.ok("inspect_binary", json!({ "path": "app.bin" })).await;
    for part in ["SHA-256: ", "Punto de entrada: 0x", "Rust", ".text", "Importaciones: "] {
        assert!(card.contains(part), "falta «{part}» en:\n{card}");
    }
    let head = lab.ok("read_bytes", json!({ "path": "app.bin", "length": 16 })).await;
    assert!(head.starts_with("00000000  "), "{head}");
    assert_eq!(head.lines().count(), 1);
}

#[tokio::test]
async fn goes_from_a_string_to_the_code() {
    assert_eq!(uses_mark(), MARK);
    let lab = Lab::with_binary("cadena");
    let found = lab.ok("binary_strings", json!({ "path": "app.bin", "pattern": MARK })).await;
    assert!(found.contains(MARK) && found.contains("@0x"), "{found}");

    if !cfg!(target_arch = "x86_64") {
        return;
    }
    let refs = lab.ok("find_references", json!({ "path": "app.bin", "text": MARK })).await;
    assert!(refs.contains("  en "), "{refs}");
    let code = lab.ok("disassemble", json!({ "path": "app.bin", "count": 20 })).await;
    assert!(code.lines().count() > 1, "{code}");
}

#[cfg(windows)]
#[tokio::test]
async fn resolves_imported_apis() {
    let lab = Lab::with_binary("api");
    let imports =
        lab.ok("binary_symbols", json!({ "path": "app.bin", "kind": "imports", "pattern": "!CreateFileW$" })).await;
    assert_eq!(imports.lines().count(), 1, "{imports}");
    let refs = lab.ok("find_references", json!({ "path": "app.bin", "target": "CreateFileW" })).await;
    let user = refs.lines().find(|l| l.contains("sub_")).unwrap_or_else(|| panic!("{refs}"));
    let function = user.rsplit("en ").next().unwrap().split(' ').next().unwrap();
    let code = lab.ok("disassemble", json!({ "path": "app.bin", "at": function, "count": 800 })).await;
    assert!(code.contains("!CreateFileW"), "{code}");
}

#[tokio::test]
async fn rejects_what_it_cannot_analyze() {
    let lab = Lab::with_binary("rechazo");
    lab.write("nota.txt", "hola");
    lab.write("A.class", [0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 65, 0, 0]);
    let whole = std::fs::read(lab.dir.join("app.bin")).unwrap();
    lab.write("roto.bin", &whole[..700]);

    assert!(lab.run("disassemble", json!({ "path": "nota.txt" })).await.is_error);
    assert!(lab.run("disassemble", json!({ "path": "app.bin", "at": "no_existe_este_simbolo" })).await.is_error);
    assert!(lab.run("inspect_binary", json!({ "path": "../fuera.exe" })).await.is_error);
    assert!(lab.run("find_references", json!({ "path": "app.bin" })).await.is_error);
    assert!(lab.run("disassemble", json!({ "path": "roto.bin" })).await.is_error);
    assert!(lab.ok("inspect_binary", json!({ "path": "A.class" })).await.contains("Java 21"));
}

#[test]
fn only_reads_and_asks_for_secrets() {
    let lab = Lab::new("permisos");
    let tools = ToolRegistry::local();
    for name in [
        "code_overview", "code_outline", "inspect_binary", "binary_strings", "binary_symbols", "read_bytes",
        "disassemble", "find_references",
    ] {
        let tool = tools.get(name).unwrap();
        assert_eq!(tool.risk(&json!({ "path": "src/a.bin" }), &lab.ctx), Risk::Read, "{name}");
        assert_eq!(tool.risk(&json!({ "path": "certs/x.pem" }), &lab.ctx), Risk::Sensitive, "{name}");
    }
}

#[tokio::test]
async fn maps_source_code() {
    let lab = Lab::new("codigo");
    lab.write("src/a.rs", "// fn comentada()\npub async fn uno() {}\nstruct Dos;\nfn main() {\n    let x = 1; // TODO\n}\n");
    lab.write("src/b.ts", "export class Tres {\n  metodo(a: number): void {\n    if (a) {\n    }\n  }\n}\nexport const f = (x) => x;\n");
    lab.write("src/c.py", "class Cuatro:\n    def cinco(self):\n        return 1\n");
    lab.write("src/.env", "CLAVE=1");
    lab.write("Cargo.toml", "[package]\n");

    let map = lab.ok("code_overview", json!({})).await;
    for part in ["- Rust: 1 archivos, 6 líneas", "- Python: 1 archivos", "Cargo.toml", "XXX: 1"] {
        assert!(map.contains(part), "falta «{part}» en:\n{map}");
    }
    assert!(!map.contains(".env"));

    let all = lab.ok("code_outline", json!({ "path": "src" })).await;
    assert_eq!(
        all,
        "src/a.rs:\n2\tpub async fn uno() {}\n3\tstruct Dos;\n4\tfn main()\n\
         src/b.ts:\n1\texport class Tres\n2\t  metodo(a: number): void\n7\texport const f = (x) => x;\n\
         src/c.py:\n1\tclass Cuatro:\n2\t    def cinco(self):"
    );
    let one = lab.ok("code_outline", json!({ "name": "cinco" })).await;
    assert_eq!(one, "src/c.py:\n2\t    def cinco(self):");
}
