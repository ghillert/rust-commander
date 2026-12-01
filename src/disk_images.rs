//! Read-only disk image mounting and browsing.

use crate::filesystem::{Entry, Location};
use anyhow::{Context, Result, ensure};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

static ATTACH: Mutex<()> = Mutex::new(());

pub(crate) enum Contents {
    Archive(Location, Vec<Entry>),
    Mounted(Vec<PathBuf>),
}

pub(crate) fn supported(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return false;
    };
    match std::env::consts::OS {
        "macos" => ["iso", "dmg", "cdr", "img", "sparseimage"]
            .iter()
            .any(|kind| extension.eq_ignore_ascii_case(kind)),
        "windows" => ["iso", "vhd", "vhdx"]
            .iter()
            .any(|kind| extension.eq_ignore_ascii_case(kind)),
        "linux" => extension.eq_ignore_ascii_case("iso"),
        _ => false,
    }
}

pub(crate) fn open(path: &Path, browse: bool) -> Result<Contents> {
    if browse
        && path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("iso"))
    {
        let location = Location::Archive {
            file: path.to_owned(),
            prefix: PathBuf::new(),
        };
        return match crate::filesystem::list(&location) {
            Ok(entries) => Ok(Contents::Archive(location, entries)),
            Err(error) => mount(path).map(Contents::Mounted).with_context(|| {
                format!("Could not read the ISO directly ({error:#}) or mount it")
            }),
        };
    }
    mount(path).map(Contents::Mounted)
}

fn mount(path: &Path) -> Result<Vec<PathBuf>> {
    ensure!(
        supported(path),
        "This disk image cannot be mounted on this platform."
    );
    ensure!(
        path.is_absolute() && std::fs::metadata(path)?.is_file(),
        "Choose a local disk image file."
    );
    // Rechecking after acquiring this lock lets multiple windows reuse an existing mount.
    let _attach = ATTACH
        .lock()
        .map_err(|_| anyhow::anyhow!("Disk image mounting is unavailable."))?;
    #[cfg(target_os = "macos")]
    let volumes = macos::mount(path)?;
    #[cfg(target_os = "windows")]
    let volumes = windows::mount(path)?;
    #[cfg(target_os = "linux")]
    let volumes = linux::mount(path)?;
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    let volumes: Vec<PathBuf> = Vec::new();
    ensure!(
        !volumes.is_empty(),
        "The disk image has no mounted volumes to browse."
    );
    Ok(volumes)
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn output(command: &mut std::process::Command) -> Result<Vec<u8>> {
    let result = command.output()?;
    if !result.status.success() {
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        let diagnostic = diagnostic.trim();
        if diagnostic.is_empty() {
            anyhow::bail!("Disk image mounting failed ({})", result.status);
        }
        anyhow::bail!("{diagnostic}");
    }
    Ok(result.stdout)
}
