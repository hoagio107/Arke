//! CLI entry point for `arke-shellguard`.
//!
//! Modes:
//! - `--dry-run`: runs all 5 pure watchdog recovery scenarios in memory (zero OS/registry writes)
//!   and prints a JSON proof report.
//! - `--restore`: restores any pending Explorer taskbar / auto-hide / work-area / minimized
//!   metrics from `shell-state.json` and clears `HKCU\...\Winlogon\Shell` if it points to Arke.
//! - `--panic`: immediately restores desktop state, clears `HKCU\...\Winlogon\Shell`, and starts
//!   Windows Explorer.
//! - `--beside <host_pid> <ready_event> <stop_event>`: watches an `arke-shell` host in Beside mode.
//! - `--shell`: runs as the `Winlogon\Shell` watchdog managing `arke-shell.exe --shell`.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::io::Write as _;
use std::process::ExitCode;

use arke_shellguard::beside::BesideArgs;
use arke_shellguard::runner;

fn write_stdout_line(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{text}");
}

fn write_stderr_line(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{text}");
}

fn print_usage() {
    write_stdout_line(
        "arke-shellguard: crash-safe watchdog for Arke Shell\n\
         Usage:\n\
           arke-shellguard --dry-run\n\
           arke-shellguard --restore\n\
           arke-shellguard --panic\n\
           arke-shellguard --beside <host_pid> <ready_event> <stop_event>\n\
           arke-shellguard --shell\n\
           arke-shellguard --version",
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return ExitCode::SUCCESS;
    };

    match cmd {
        "--version" | "-V" => {
            write_stdout_line(&format!("arke-shellguard {}", env!("CARGO_PKG_VERSION")));
            ExitCode::SUCCESS
        }
        "--help" | "-h" => {
            print_usage();
            ExitCode::SUCCESS
        }
        "--dry-run" => {
            let report = runner::run_dry_run();
            if let Ok(json) = serde_json::to_string_pretty(&report) {
                write_stdout_line(&json);
            }
            if report.all_passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        "--restore" => run_restore(),
        "--panic" => run_panic(),
        "--beside" => run_beside_cmd(&args[1..]),
        "--shell" => run_shell_cmd(),
        other => {
            write_stderr_line(&format!("arke-shellguard: unknown flag '{other}'"));
            print_usage();
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn run_restore() -> ExitCode {
    use arke_shellguard::win::{hotkey, registry};

    let restored = hotkey::restore_desktop_state_now();
    if let Some(current) = registry::read_hkcu_shell()
        && current.to_ascii_lowercase().contains("arke-shell")
    {
        let _ = registry::clear_hkcu_shell();
    }
    if restored {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(not(windows))]
fn run_restore() -> ExitCode {
    ExitCode::SUCCESS
}

#[cfg(windows)]
fn run_panic() -> ExitCode {
    use arke_shellguard::machine::EXPLORER_WAIT_MS;
    use arke_shellguard::win::{hotkey, procs, registry};

    let _ = hotkey::restore_desktop_state_now();
    let _ = registry::clear_hkcu_shell();
    let ok = procs::start_explorer_and_wait(EXPLORER_WAIT_MS);
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(not(windows))]
fn run_panic() -> ExitCode {
    ExitCode::SUCCESS
}

fn parse_beside(rest: &[String]) -> Option<BesideArgs> {
    if rest.len() < 3 {
        return None;
    }
    let host_pid = rest[0].parse::<u32>().ok()?;
    Some(BesideArgs {
        host_pid,
        ready_event: rest[1].clone(),
        stop_event: rest[2].clone(),
    })
}

#[cfg(windows)]
fn run_beside_cmd(rest: &[String]) -> ExitCode {
    use arke_shellguard::beside;
    use arke_shellguard::win::hotkey::WinBesideWorld;

    let Some(cfg) = parse_beside(rest) else {
        write_stderr_line(
            "arke-shellguard: --beside requires <host_pid> <ready_event> <stop_event>",
        );
        return ExitCode::FAILURE;
    };
    let mut world = WinBesideWorld::open(&cfg);
    let _ = beside::run_beside(&mut world);
    ExitCode::SUCCESS
}

#[cfg(not(windows))]
fn run_beside_cmd(rest: &[String]) -> ExitCode {
    if parse_beside(rest).is_none() {
        write_stderr_line(
            "arke-shellguard: --beside requires <host_pid> <ready_event> <stop_event>",
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(windows)]
fn run_shell_cmd() -> ExitCode {
    use arke_shellguard::win::hotkey::WinGuardSys;

    let Some(mut sys) = WinGuardSys::new() else {
        write_stderr_line("arke-shellguard: could not initialize shell state directory");
        return ExitCode::FAILURE;
    };
    let _ = runner::run(&mut sys, false);
    ExitCode::SUCCESS
}

#[cfg(not(windows))]
fn run_shell_cmd() -> ExitCode {
    ExitCode::SUCCESS
}
