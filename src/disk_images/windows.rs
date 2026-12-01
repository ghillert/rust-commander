use anyhow::{Context, Result};
use std::{
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn mount(path: &Path) -> Result<Vec<PathBuf>> {
    // The filename is passed through the environment as data, never interpolated into PowerShell.
    let script = r#"
        $ErrorActionPreference = 'Stop'
        $ProgressPreference = 'SilentlyContinue'
        $path = $env:RUST_COMMANDER_DISK_IMAGE
        $image = Get-DiskImage -ImagePath $path
        if (!$image.Attached) {
            $image = Mount-DiskImage -ImagePath $path -Access ReadOnly -PassThru
        }
        if ([IO.Path]::GetExtension($path) -ieq '.iso') {
            $volumes = $image | Get-Volume
        } else {
            $volumes = $image | Get-Disk | Get-Partition | Get-Volume
        }
        $volumes | ForEach-Object { if ($_.DriveLetter) { $_.DriveLetter } }
    "#;
    let powershell = PathBuf::from(
        std::env::var_os("SystemRoot").context("Windows system folder is unavailable.")?,
    )
    .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let bytes = super::output(
        Command::new(powershell)
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("RUST_COMMANDER_DISK_IMAGE", path)
            .creation_flags(0x08000000),
    )?; // CREATE_NO_WINDOW
    let letters = String::from_utf8_lossy(&bytes);
    Ok(letters
        .lines()
        .filter_map(|line| match line.trim().as_bytes() {
            [letter] if letter.is_ascii_alphabetic() => Some(PathBuf::from(format!(
                "{}:\\",
                char::from(letter.to_ascii_uppercase())
            ))),
            _ => None,
        })
        .collect())
}
