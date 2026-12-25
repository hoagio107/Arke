//! Persistent headless stdio JSON-lines worker (`--serve`) and CLI diagnostic runner (`--test`).

use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine as _;

use crate::decoders;
use crate::protocol::{PluginConfig, RenderRequest, RenderResponse, load_active_config};

/// Worker automatically exits after this long with no requests from Arke.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Minimum interval between reloading `config.json` in `--serve`.
const CONFIG_RECHECK: Duration = Duration::from_secs(2);
/// Hard cap on a single JSON-line render request read from stdin (64 KiB).
const MAX_REQ_BYTES: usize = 64 * 1024;

/// Runs the persistent headless stdio JSON-lines worker (`arke-design-preview --serve`).
///
/// Never initializes GPUI or DirectX, keeping startup under a few milliseconds and RAM minimal.
pub(crate) fn serve() {
    let (tx, rx) = flume::bounded::<RenderRequest>(32);
    let _ = std::thread::Builder::new()
        .name("design-preview-stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = stdin.lock();
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let read = (&mut reader)
                    .take((MAX_REQ_BYTES + 1) as u64)
                    .read_until(b'\n', &mut buf);
                match read {
                    Ok(0) | Err(_) => break,
                    Ok(n) if n > MAX_REQ_BYTES => break,
                    Ok(_) => {
                        let Ok(line) = std::str::from_utf8(&buf) else {
                            continue;
                        };
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(req) = serde_json::from_str::<RenderRequest>(trimmed)
                            && tx.send(req).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

    let mut config = load_active_config();
    let mut last_cfg = Instant::now();
    let mut out = std::io::stdout().lock();

    while let Ok(req) = rx.recv_timeout(IDLE_TIMEOUT) {
        if last_cfg.elapsed() >= CONFIG_RECHECK {
            config = load_active_config();
            last_cfg = Instant::now();
        }
        let reply = handle_request(&req, &config);
        let json = serde_json::to_string(&reply).unwrap_or_else(|_| {
            format!(
                r#"{{"id":{},"ok":false,"width":0,"height":0,"page":0,"pages":0,"png_base64":null,"meta":[],"error":"failed to serialize reply"}}"#,
                req.id
            )
        });
        if writeln!(out, "{json}").and_then(|()| out.flush()).is_err() {
            break;
        }
    }
}

/// Processes a single [`RenderRequest`] with panic isolation so a malformed file cannot crash the
/// worker process.
pub(crate) fn handle_request(req: &RenderRequest, config: &PluginConfig) -> RenderResponse {
    if !req.op.is_empty() && req.op != "render" {
        return error_reply(req.id, format!("unknown op '{}'", req.op));
    }
    let path = req.path.clone();
    let page = req.page;
    let max_side = req.max_side.clamp(128, 3200);
    let cfg = config.clone();

    let result =
        std::panic::catch_unwind(move || decoders::decode_file(&path, page, max_side, &cfg));
    match result {
        Ok(Ok(decoded)) => {
            let (width, height) = decoded.image.dimensions();
            match decoders::encode_png(&decoded.image) {
                Ok(png_bytes) => RenderResponse {
                    id: req.id,
                    ok: true,
                    width,
                    height,
                    page: decoded.page,
                    pages: decoded.pages,
                    png_base64: Some(base64::engine::general_purpose::STANDARD.encode(png_bytes)),
                    meta: decoded.meta,
                    error: None,
                },
                Err(err) => error_reply(req.id, err),
            }
        }
        Ok(Err(err)) => error_reply(req.id, err),
        Err(_) => error_reply(req.id, "decoder panicked on malformed input".to_owned()),
    }
}

fn error_reply(id: u64, msg: String) -> RenderResponse {
    RenderResponse {
        id,
        ok: false,
        width: 0,
        height: 0,
        page: 0,
        pages: 0,
        png_base64: None,
        meta: Vec::new(),
        error: Some(msg),
    }
}

/// Runs a one-shot CLI test render (`--test <file> [--page N] [--out file.png]`).
pub(crate) fn test_cli(path: &Path, page: u32, out_png: Option<&Path>) -> std::process::ExitCode {
    let config = load_active_config();
    let started = Instant::now();
    let mut out = std::io::stdout().lock();
    let mut err_out = std::io::stderr().lock();

    match decoders::decode_file(path, page, config.max_side, &config) {
        Ok(decoded) => {
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            let (w, h) = decoded.image.dimensions();
            let _ = writeln!(
                out,
                "OK: {} ({w}x{h}, page {}/{}, {elapsed_ms:.1} ms)",
                path.display(),
                decoded.page + 1,
                decoded.pages
            );
            for (k, v) in &decoded.meta {
                let _ = writeln!(out, "  {k}: {v}");
            }
            if let Some(dest) = out_png {
                match decoders::encode_png(&decoded.image)
                    .and_then(|bytes| std::fs::write(dest, bytes).map_err(|e| e.to_string()))
                {
                    Ok(()) => {
                        let _ = writeln!(out, "Saved PNG to {}", dest.display());
                    }
                    Err(e) => {
                        let _ = writeln!(err_out, "Failed to save PNG: {e}");
                        return std::process::ExitCode::FAILURE;
                    }
                }
            }
            std::process::ExitCode::SUCCESS
        }
        Err(msg) => {
            let _ = writeln!(err_out, "ERROR: {} — {msg}", path.display());
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_request_encodes_valid_base64_png_for_obj() {
        let dir = tempfile::tempdir().unwrap();
        let obj = dir.path().join("tri.obj");
        std::fs::write(&obj, "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n").unwrap();

        let req = RenderRequest {
            id: 42,
            op: "render".to_owned(),
            path: obj,
            page: 0,
            max_side: 256,
        };
        let reply = handle_request(&req, &PluginConfig::default());
        assert_eq!(reply.id, 42);
        assert!(reply.ok, "expected ok reply, error={:?}", reply.error);
        assert!(reply.width > 0 && reply.height > 0);
        let b64 = reply.png_base64.expect("png base64");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .expect("valid base64");
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
