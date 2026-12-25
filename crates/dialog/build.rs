// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Build script for `arke-dialog`: captures the commit hash for `dialog.log` and embeds a
//! `VERSIONINFO` resource into the `cdylib` (`arke_dialog.dll`) only.

#![cfg_attr(
    windows,
    expect(
        clippy::panic,
        reason = "A failing build script should stop the build with the reason"
    )
)]

fn main() {
    #[cfg(windows)]
    {
        version_resource("Arke Open and Save dialogs", "arke_dialog.dll");
        exports_def();
    }

    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("--no-optional-locks")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let hash = git(&["rev-parse", "--short=8", "HEAD"]).unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=ARKE_DIALOG_COMMIT={hash}");
    if let Some(dir) = git(&["rev-parse", "--git-dir"]) {
        println!("cargo:rerun-if-changed={dir}/HEAD");
    }
    if let Some(common) = git(&["rev-parse", "--git-common-dir"]) {
        let branch = git(&["symbolic-ref", "-q", "HEAD"]);
        for rel in std::iter::once("packed-refs".to_owned()).chain(branch) {
            let path = format!("{common}/{rel}");
            if std::path::Path::new(&path).exists() {
                println!("cargo:rerun-if-changed={path}");
            }
        }
    }
}

/// Embeds Windows version info into the DLL only (`compile_for_cdylib` avoids LNK1123 colliding
/// with `arke.exe`'s own resource when `arke-app` links this crate as an `rlib`).
#[cfg(windows)]
fn version_resource(description: &str, file: &str) {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let nums: Vec<u32> = ver
        .split(['.', '-', '+'])
        .take(3)
        .map(|part| part.parse().unwrap_or(0))
        .collect();
    let commas = format!(
        "{},{},{},0",
        nums.first().copied().unwrap_or(0),
        nums.get(1).copied().unwrap_or(0),
        nums.get(2).copied().unwrap_or(0),
    );
    let rc = format!(
        "1 VERSIONINFO\n\
         FILEVERSION {commas}\n\
         PRODUCTVERSION {commas}\n\
         FILEOS 0x40004\n\
         FILETYPE 0x2\n\
         BEGIN\n\
           BLOCK \"StringFileInfo\"\n\
           BEGIN\n\
             BLOCK \"040904B0\"\n\
             BEGIN\n\
               VALUE \"CompanyName\", \"Arke\"\n\
               VALUE \"FileDescription\", \"{description}\"\n\
               VALUE \"ProductName\", \"Arke\"\n\
               VALUE \"FileVersion\", \"{ver}\"\n\
               VALUE \"ProductVersion\", \"{ver}\"\n\
               VALUE \"OriginalFilename\", \"{file}\"\n\
               VALUE \"LegalCopyright\", \"AGPL-3.0-only\"\n\
             END\n\
           END\n\
           BLOCK \"VarFileInfo\"\n\
           BEGIN\n\
             VALUE \"Translation\", 0x0409, 0x04B0\n\
           END\n\
         END\n"
    );
    let path = out.join("version.rc");
    if let Err(err) = std::fs::write(&path, rc) {
        panic!("writing {}: {err}", path.display());
    }
    if let Err(err) =
        embed_resource::compile_for_cdylib(&path, embed_resource::NONE).manifest_optional()
    {
        panic!("embedding DLL version resource: {err}");
    }
}

/// Marks COM entry points `PRIVATE` in a module-definition file so MSVC does not emit `LNK4104`.
#[cfg(windows)]
fn exports_def() {
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env != "msvc" {
        return;
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let def = out.join("arke_dialog.def");
    let contents = "EXPORTS\n    DllGetClassObject PRIVATE\n    DllCanUnloadNow PRIVATE\n";
    if let Err(err) = std::fs::write(&def, contents) {
        panic!("writing {}: {err}", def.display());
    }
    println!("cargo:rustc-cdylib-link-arg=/DEF:{}", def.display());
}
