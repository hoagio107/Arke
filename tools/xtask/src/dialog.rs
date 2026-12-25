// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Fork release helpers: generating update signing keypairs (`cargo xtask keygen`) and building
//! `arke_dialog.dll` so `crates/app/build.rs` embeds it inside `arke.exe`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, anyhow, ensure};

use crate::{Arch, UPDATE_KEYS_FILE, root, secret_key_from};

/// Generates an unencrypted minisign keypair into `dir` (`arke-update.key` and `arke-update.pub`)
/// and returns the base64 public key for `crates/app/src/update_sig.rs`.
pub(crate) fn write_keygen(dir: &Path, force: bool) -> Result<String> {
    let key_path = dir.join("arke-update.key");
    let pub_path = dir.join("arke-update.pub");
    ensure!(
        force || (!key_path.exists() && !pub_path.exists()),
        "{} or {} already exists (pass --force to overwrite)",
        key_path.display(),
        pub_path.display()
    );
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let pair = minisign::KeyPair::generate_unencrypted_keypair()
        .map_err(|e| anyhow!("generating minisign keypair: {e}"))?;
    let secret_text = pair
        .sk
        .to_box(None)
        .map_err(|e| anyhow!("encoding secret key: {e}"))?
        .to_string();
    let public_b64 = pair.pk.to_base64();
    let public_text =
        format!("untrusted comment: minisign public key (Arke update signing)\n{public_b64}\n");
    // Sanity-check that the written secret text round-trips through `secret_key_from`.
    let parsed = secret_key_from(&secret_text)?;
    let probe = minisign::sign(None, &parsed, std::io::Cursor::new(b"probe"), None, None)
        .map_err(|e| anyhow!("self-test sign failed: {e}"))?;
    minisign::verify(
        &pair.pk,
        &probe,
        std::io::Cursor::new(b"probe"),
        true,
        false,
        false,
    )
    .map_err(|e| anyhow!("self-test verify failed: {e}"))?;
    std::fs::write(&key_path, &secret_text)
        .with_context(|| format!("writing {}", key_path.display()))?;
    std::fs::write(&pub_path, &public_text)
        .with_context(|| format!("writing {}", pub_path.display()))?;
    Ok(public_b64)
}

/// `cargo xtask keygen <dir> [--force]`: creates a fork update signing keypair outside the repo.
pub(crate) fn cmd_keygen(args: &[String]) -> Result<()> {
    let force = args.iter().any(|a| a == "--force");
    let dir = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .map(PathBuf::from)
        .context("usage: cargo xtask keygen <dir> [--force]")?;
    let public_b64 = write_keygen(&dir, force)?;
    println!("Public key (put into {UPDATE_KEYS_FILE} KEYS):");
    println!("  {public_b64}");
    println!();
    println!(
        "Secret key written to: {} (keep private; paste its full contents into GitHub Secret MINISIGN_SECRET_KEY)",
        dir.join("arke-update.key").display()
    );
    Ok(())
}

/// Env var name read by `crates/app/build.rs` for embedding `arke_dialog.dll` for `arch`.
pub(crate) fn embed_dialog_env_var(arch: Arch) -> String {
    let target_arch = arch.target.split('-').next().unwrap_or(arch.name);
    format!("ARKE_EMBED_DIALOG_DLL_{}", target_arch.to_ascii_uppercase())
}

/// Builds `arke_dialog.dll` for every target architecture in `arches` (Windows only) and returns
/// the per-architecture `ARKE_EMBED_DIALOG_DLL_<ARCH>` environment bindings for `arke-app`.
pub(crate) fn build_dialog_dll(
    cargo: &str,
    profile: &str,
    arches: &[Arch],
    target_dir: &Path,
    env_vars: &[(&str, &str)],
) -> Result<Vec<(String, PathBuf)>> {
    let mut cmd = Command::new(cargo);
    cmd.args(["build", "--profile", profile, "-p", "arke-dialog", "--lib"]);
    for arch in arches {
        cmd.args(["--target", arch.target]);
    }
    let status = cmd
        .env("CARGO_TARGET_DIR", target_dir)
        .envs(env_vars.iter().copied())
        .current_dir(root())
        .status()
        .with_context(|| format!("running {cargo} build (arke-dialog)"))?;
    ensure!(status.success(), "arke-dialog build failed");
    let mut out = Vec::with_capacity(arches.len());
    for arch in arches {
        let dll = target_dir
            .join(arch.target)
            .join(profile)
            .join("arke_dialog.dll");
        ensure!(
            dll.is_file(),
            "expected built dialog proxy at {}",
            dll.display()
        );
        out.push((embed_dialog_env_var(*arch), dll));
    }
    // Also build the 32-bit WOW64 proxy (`i686-pc-windows-msvc`) for x64 builds when that target
    // is installed so 32-bit apps on 64-bit Windows use Arke's dialogs too.
    let building_x64 = arches.iter().any(|a| a.target == "x86_64-pc-windows-msvc");
    if building_x64 {
        let x86_target = "i686-pc-windows-msvc";
        if rustup_has_target(x86_target) {
            let status = Command::new(cargo)
                .args([
                    "build",
                    "--profile",
                    profile,
                    "-p",
                    "arke-dialog",
                    "--lib",
                    "--target",
                    x86_target,
                ])
                .env("CARGO_TARGET_DIR", target_dir)
                .envs(env_vars.iter().copied())
                .current_dir(root())
                .status()
                .with_context(|| format!("running {cargo} build (arke-dialog x86)"))?;
            ensure!(status.success(), "arke-dialog x86 build failed");
            let dll_x86 = target_dir
                .join(x86_target)
                .join(profile)
                .join("arke_dialog.dll");
            ensure!(
                dll_x86.is_file(),
                "expected built 32-bit dialog proxy at {}",
                dll_x86.display()
            );
            out.push(("ARKE_EMBED_DIALOG_DLL_X86".to_owned(), dll_x86));
        } else {
            eprintln!(
                "warning: rustup target {x86_target} is not installed; skipping 32-bit WOW64 dialog proxy DLL"
            );
        }
    }
    Ok(out)
}

fn rustup_has_target(target: &str) -> bool {
    Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .is_ok_and(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|line| line.trim() == target)
        })
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "a failing test should stop right there")]
mod tests {
    use super::*;
    use crate::ARCHES;

    #[test]
    fn keygen_writes_valid_keypair_and_maps_dialog_env_vars() {
        let dir = tempfile::tempdir().unwrap();
        let pub_b64 = write_keygen(dir.path(), false).unwrap();
        assert!(write_keygen(dir.path(), false).is_err());
        let sk_text = std::fs::read_to_string(dir.path().join("arke-update.key")).unwrap();
        let pk_text = std::fs::read_to_string(dir.path().join("arke-update.pub")).unwrap();
        assert!(pk_text.contains(&pub_b64));
        let sk = secret_key_from(&sk_text).unwrap();
        let pk = minisign::PublicKey::from_base64(&pub_b64).unwrap();
        let sig = minisign::sign(None, &sk, std::io::Cursor::new(b"arke"), None, None).unwrap();
        minisign::verify(&pk, &sig, std::io::Cursor::new(b"arke"), true, false, false).unwrap();

        assert_eq!(
            embed_dialog_env_var(ARCHES[0]),
            "ARKE_EMBED_DIALOG_DLL_X86_64"
        );
        assert_eq!(
            embed_dialog_env_var(ARCHES[1]),
            "ARKE_EMBED_DIALOG_DLL_AARCH64"
        );
    }
}
