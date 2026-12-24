//! Generación del disco de configuración inicial (cloud-init, origen *NoCloud*).
//!
//! Se usan las imágenes **oficiales sin modificar** de Ubuntu y Alpine; Kyo solo adjunta un
//! pequeño disco FAT con etiqueta `CIDATA` que contiene `user-data`, `meta-data` y
//! `network-config`. cloud-init lo lee en el primer arranque para crear el usuario, el hostname,
//! el autologin en la consola serie y la configuración de red.

use std::io::{Cursor, Write};
use std::path::Path;

use crate::error::{Result, VmError};
use crate::machine::Distro;

/// Tamaño del disco seed (FAT12).
const SEED_SIZE: usize = 1024 * 1024;

#[derive(Clone, Debug)]
pub struct CloudInitConfig {
    pub instance_id: String,
    pub hostname: String,
    pub username: String,
    /// Contraseña en claro: se guarda **solo como hash SHA-512 crypt** en el seed.
    pub password: Option<String>,
    /// Inicia sesión automáticamente en la consola serie de Kyo.
    pub autologin: bool,
    pub distro: Distro,
}

pub fn render_meta_data(cfg: &CloudInitConfig) -> String {
    format!(
        "instance-id: {}\nlocal-hostname: {}\n",
        cfg.instance_id, cfg.hostname
    )
}

/// Red opcional: si el cable virtual está desconectado el arranque no espera a la red, y en
/// cuanto el usuario la activa se obtiene IP por DHCP automáticamente.
pub fn render_network_config() -> String {
    "version: 2\n\
     ethernets:\n  \
       kyo-nic:\n    \
         match:\n      \
           name: \"e*\"\n    \
         dhcp4: true\n    \
         optional: true\n"
        .to_string()
}

pub fn render_user_data(cfg: &CloudInitConfig) -> Result<String> {
    let u = &cfg.username;
    let (group, shell) = match cfg.distro {
        Distro::Ubuntu => ("sudo", "/bin/bash"),
        Distro::Alpine => ("wheel", "/bin/ash"),
    };

    let mut y = String::from("#cloud-config\n");
    y += &format!("hostname: {}\nmanage_etc_hosts: true\n", cfg.hostname);
    y += "ssh_pwauth: false\ndisable_root: true\n";
    y += "users:\n";
    y += &format!("  - name: {u}\n    gecos: Kyo\n    groups: [{group}]\n    shell: {shell}\n");
    y += "    sudo: \"ALL=(ALL) NOPASSWD:ALL\"\n";
    match &cfg.password {
        Some(pw) => {
            let hash = hash_password(pw)?;
            y += &format!("    lock_passwd: false\n    passwd: \"{hash}\"\n");
        }
        None => y += "    lock_passwd: true\n",
    }

    let mut files = String::new();
    let mut runcmd = String::new();

    if cfg.distro == Distro::Ubuntu {
        // Privacidad: sin noticias del MOTD (consultan servidores de Canonical).
        files += "  - path: /etc/default/motd-news\n    content: |\n      ENABLED=0\n";
    }

    if cfg.autologin {
        match cfg.distro {
            Distro::Ubuntu => {
                files += "  - path: /etc/systemd/system/serial-getty@ttyS0.service.d/kyo-autologin.conf\n";
                files += "    content: |\n      [Service]\n      ExecStart=\n";
                files += &format!(
                    "      ExecStart=-/sbin/agetty --autologin {u} --keep-baud 115200,38400,9600 %I $TERM\n"
                );
                runcmd += "  - [systemctl, daemon-reload]\n";
                runcmd += "  - [systemctl, restart, serial-getty@ttyS0.service]\n";
            }
            Distro::Alpine => {
                files += "  - path: /usr/local/bin/kyo-autologin\n    permissions: \"0755\"\n";
                files += &format!("    content: |\n      #!/bin/sh\n      exec /bin/login -f {u}\n");
                runcmd += "  - sed -i 's|^ttyS0::.*|ttyS0::respawn:/sbin/getty -n -l /usr/local/bin/kyo-autologin 115200 ttyS0 vt100|' /etc/inittab\n";
                runcmd += "  - kill -HUP 1\n";
            }
        }
    }

    if !files.is_empty() {
        y += "write_files:\n";
        y += &files;
    }
    if !runcmd.is_empty() {
        y += "runcmd:\n";
        y += &runcmd;
    }
    Ok(y)
}

/// Escribe el disco seed `CIDATA` en `path`.
pub fn write_seed_image(cfg: &CloudInitConfig, path: &Path) -> Result<()> {
    let files = [
        ("meta-data", render_meta_data(cfg)),
        ("user-data", render_user_data(cfg)?),
        ("network-config", render_network_config()),
    ];

    let map = |e: std::io::Error| VmError::CloudInit(e.to_string());
    let mut disk = Cursor::new(vec![0u8; SEED_SIZE]);
    fatfs::format_volume(
        &mut disk,
        fatfs::FormatVolumeOptions::new()
            .volume_label(*b"CIDATA     ")
            .fat_type(fatfs::FatType::Fat12),
    )
    .map_err(map)?;
    {
        let fs = fatfs::FileSystem::new(&mut disk, fatfs::FsOptions::new()).map_err(map)?;
        let root = fs.root_dir();
        for (name, content) in &files {
            let mut f = root.create_file(name).map_err(map)?;
            f.truncate().map_err(map)?;
            f.write_all(content.as_bytes()).map_err(map)?;
        }
    }
    std::fs::write(path, disk.into_inner())?;
    Ok(())
}

fn hash_password(password: &str) -> Result<String> {
    let params = sha_crypt::Sha512Params::new(5000)
        .map_err(|e| VmError::CloudInit(format!("parámetros de hash: {e:?}")))?;
    sha_crypt::sha512_simple(password, &params)
        .map_err(|e| VmError::CloudInit(format!("hash de contraseña: {e:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn cfg(distro: Distro) -> CloudInitConfig {
        CloudInitConfig {
            instance_id: "kyo-dev".into(),
            hostname: "kyo".into(),
            username: "kyo".into(),
            password: Some("secreto".into()),
            autologin: true,
            distro,
        }
    }

    #[test]
    fn password_is_hashed_never_plain() {
        let ud = render_user_data(&cfg(Distro::Ubuntu)).unwrap();
        assert!(ud.starts_with("#cloud-config\n"));
        assert!(!ud.contains("secreto"));
        assert!(ud.contains("passwd: \"$6$"));
        assert!(ud.contains("--autologin kyo"));
        assert!(ud.contains("motd-news"));
    }

    #[test]
    fn alpine_uses_wheel_and_inittab() {
        let ud = render_user_data(&cfg(Distro::Alpine)).unwrap();
        assert!(ud.contains("groups: [wheel]"));
        assert!(ud.contains("/etc/inittab"));
    }

    #[test]
    fn seed_image_is_readable_fat_with_cidata_label() {
        let dir = std::env::temp_dir().join(format!("kyo-seed-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("seed.img");
        write_seed_image(&cfg(Distro::Ubuntu), &path).unwrap();

        let file = std::fs::File::open(&path).unwrap();
        let fs = fatfs::FileSystem::new(file, fatfs::FsOptions::new()).unwrap();
        assert_eq!(fs.volume_label().trim(), "CIDATA");
        let mut names: Vec<String> = fs.root_dir().iter().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["meta-data", "network-config", "user-data"]);

        let mut ud = String::new();
        fs.root_dir().open_file("user-data").unwrap().read_to_string(&mut ud).unwrap();
        assert!(ud.starts_with("#cloud-config"));
        drop(fs);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
