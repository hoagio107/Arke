//! Standalone Windows Shell companion binary for Arke (`arke-shell`).
//!
//! Runs strictly out-of-process from `arke.exe` and pairs with `arke-shellguard` for crash-safe
//! taskbar/work-area/shell recovery.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failing test should stop right there"
    )
)]

mod art;
mod config;
mod desktop;
mod host;
mod keys;
mod launcher;
mod probe;
mod shell_mode;
mod taskbar;
mod tray;

use std::io::Write as _;
use std::process::ExitCode;

use host::{HostOptions, ShellMode, SingleInstanceLock};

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
        "arke-shell: optional standalone Windows Shell companion for Arke\n\
         Usage:\n\
           arke-shell                        Start Windows 11-style taskbar companion (Beside mode)\n\
           arke-shell --shell [--ready-event NAME]  Start in Explorer-less Shell mode\n\
           arke-shell --shell-probe          Read-only JSON desktop & shell diagnostic\n\
           arke-shell --version\n\
           arke-shell --help",
    );
}

fn parse_host_options(args: &[String]) -> HostOptions {
    let mut mode = None;
    let mut ready_event = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--shell" => mode = Some(ShellMode::Shell),
            "--beside" => mode = Some(ShellMode::Beside),
            "--ready-event" => {
                if let Some(name) = args.get(i + 1) {
                    ready_event = Some(name.clone());
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let resolved_mode = mode.unwrap_or_else(|| {
        if probe::collect().mode == "shell" {
            ShellMode::Shell
        } else {
            ShellMode::Beside
        }
    });
    HostOptions {
        mode: resolved_mode,
        ready_event,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            write_stdout_line(&format!("arke-shell {}", env!("CARGO_PKG_VERSION")));
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h") => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Some("--shell-probe") => {
            let report = probe::collect();
            return match serde_json::to_string_pretty(&report) {
                Ok(json) => {
                    write_stdout_line(&json);
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    write_stderr_line(&format!("arke-shell: failed to format probe: {err}"));
                    ExitCode::FAILURE
                }
            };
        }
        _ => {}
    }

    let _instance_lock = match SingleInstanceLock::try_acquire() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            write_stderr_line("arke-shell: another instance is already running in this session");
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            write_stderr_line(&format!("arke-shell: single-instance check failed: {err}"));
            return ExitCode::FAILURE;
        }
    };

    let opts = parse_host_options(&args);
    taskbar::view::run_shell_ui(opts);
    ExitCode::SUCCESS
}
