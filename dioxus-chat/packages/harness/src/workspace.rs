//! Carpeta de trabajo: toda ruta que llega del modelo se resuelve y valida aquí.

use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Workspace {
    root: PathBuf,
}

/// Carpetas cuyo contenido son secretos o puede acabar ejecutándose.
const SENSITIVE_DIRS: [&str; 11] = [
    ".git", ".kyo", ".claude", ".ssh", ".aws", ".vscode", ".github", ".husky", "appdata", "windowspowershell",
    "powershell",
];
const SENSITIVE_EXT: [&str; 5] = ["pem", "key", "pfx", "p12", "kdbx"];
const SENSITIVE_FILES: [&str; 11] = [
    ".mcp.json", ".npmrc", ".netrc", "id_rsa", "id_ed25519", ".gitconfig", ".bashrc", ".bash_profile", ".profile",
    ".zshrc", ".zprofile",
];

impl Workspace {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, String> {
        let root = root.as_ref();
        let canonical = root
            .canonicalize()
            .map_err(|e| format!("No se pudo abrir {}: {e}", root.display()))?;
        if !canonical.is_dir() {
            return Err(format!("{} no es una carpeta", root.display()));
        }
        Ok(Self { root: canonical })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Ruta sin el prefijo `\\?\`, que muchos programas de Windows no aceptan.
    pub fn display_root(&self) -> String {
        plain(&self.root)
    }

    /// Resuelve una ruta del modelo siguiendo enlaces y rechaza las que salen de la carpeta.
    /// El archivo puede no existir todavía.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, String> {
        let requested = Path::new(path.trim());
        let outside = || format!("La ruta «{path}» está fuera de la carpeta de trabajo");

        // Flujos alternativos de NTFS (`archivo:flujo`) y nombres que Windows normaliza.
        for part in requested.components() {
            if let Component::Normal(name) = part {
                let name = name.to_string_lossy();
                if name.contains(':') || name.ends_with('.') || name.ends_with(' ') {
                    return Err(format!("Nombre de archivo no permitido: «{name}»"));
                }
            }
        }

        let joined = self.root.join(requested);
        let mut existing = joined.as_path();
        let mut pending = Vec::new();
        let mut resolved = loop {
            match existing.canonicalize() {
                Ok(real) => break real,
                // Un enlace roto existe pero no se puede resolver: no se escribe a través de él.
                Err(_) if existing.symlink_metadata().is_ok() => return Err(outside()),
                Err(_) => {
                    let name = existing.file_name().ok_or_else(outside)?;
                    pending.push(name.to_owned());
                    existing = existing.parent().ok_or_else(outside)?;
                }
            }
        };
        for name in pending.into_iter().rev() {
            resolved.push(name);
        }
        if resolved.starts_with(&self.root) {
            Ok(resolved)
        } else {
            Err(outside())
        }
    }

    /// Ruta relativa a la raíz, con `/`.
    pub fn relative(&self, path: &Path) -> String {
        let rel = path.strip_prefix(&self.root).unwrap_or(path);
        let s = rel.to_string_lossy().replace('\\', "/");
        if s.is_empty() { ".".into() } else { s }
    }

    /// `path` debe venir de [`Workspace::resolve`] o de recorrer la raíz.
    pub fn is_sensitive(&self, path: &Path) -> bool {
        let rel = self.relative(path).to_lowercase();
        let mut parts = rel.split('/').rev();
        let file = parts.next().unwrap_or_default();
        let ext = file.rsplit_once('.').map(|(_, e)| e).unwrap_or_default();
        file.starts_with(".env")
            || SENSITIVE_FILES.contains(&file)
            || SENSITIVE_EXT.contains(&ext)
            || rel.split('/').any(|p| SENSITIVE_DIRS.contains(&p))
    }
}

pub(crate) fn plain(path: &Path) -> String {
    let s = path.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Carpeta temporal propia de cada prueba; se borra al soltarla.
    pub(crate) struct TempDir(pub PathBuf);
    impl TempDir {
        pub(crate) fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("kyo_harness_{}_{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn keeps_paths_inside() {
        let dir = TempDir::new();
        let root = dir.0.join("proyecto");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(dir.0.join("proyecto-otro")).unwrap();
        std::fs::write(dir.0.join("fuera.txt"), "x").unwrap();
        let ws = Workspace::open(&root).unwrap();

        assert_eq!(ws.relative(&ws.resolve("src/nuevo/a.rs").unwrap()), "src/nuevo/a.rs");
        assert_eq!(ws.relative(&ws.resolve("src/../b.rs").unwrap()), "b.rs");
        for bad in [
            "../fuera.txt",
            "../proyecto-otro/a.txt",
            "src/../../fuera.txt",
            "no_existe/../../fuera.txt",
            "a.txt:oculto",
            ".env.",
        ] {
            assert!(ws.resolve(bad).is_err(), "{bad}");
        }
        let abs = dir.0.join("fuera.txt");
        assert!(ws.resolve(&abs.to_string_lossy()).is_err());
    }

    #[test]
    fn flags_sensitive_files() {
        let dir = TempDir::new();
        let ws = Workspace::open(&dir.0).unwrap();
        for p in [".env", ".ENV.local", "a/.git/hooks/pre-commit", "certs/x.pem", ".mcp.json", "Documents/WindowsPowerShell/profile.ps1"] {
            assert!(ws.is_sensitive(&ws.resolve(p).unwrap()), "{p}");
        }
        for p in ["src/main.rs", "environment.md", ".gitignore"] {
            assert!(!ws.is_sensitive(&ws.resolve(p).unwrap()), "{p}");
        }
    }
}
