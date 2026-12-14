//! The HTTP side of Claudius web view. Listens on this computer only.

use super::tiles::{Renderer, Res, View};
use claudius_assets::BlockPalette;
use claudius_store::StoreSource;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};
use tiny_http::{Header, Request, Response, Server};

const PAGE: &str = include_str!("page.html");
const WORKERS: usize = 6;

/// Delete the oldest cached tiles until the cache is within `limit` bytes.
pub fn prune_tile_cache(cache: &Path, limit: u64) -> std::io::Result<()> {
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let Ok(dirs) = std::fs::read_dir(cache) else {
        return Ok(());
    };
    for dir in dirs {
        let dir = dir?;
        if !dir.file_type()?.is_dir() {
            continue;
        }
        for f in std::fs::read_dir(dir.path())? {
            let f = f?;
            let m = f.metadata()?;
            files.push((m.modified()?, m.len(), f.path()));
        }
    }
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort();
    for (_, len, path) in files {
        if total <= limit {
            break;
        }
        std::fs::remove_file(path)?;
        total -= len;
    }
    Ok(())
}

/// Controllable background HTTP server hosting the interactive Claudius web map viewer.
pub struct WebViewServer {
    port: u16,
    stop: Arc<AtomicBool>,
    server: Arc<Server>,
    workers: Vec<JoinHandle<()>>,
}

impl WebViewServer {
    pub fn start(
        renderer: Arc<Renderer>,
        store: PathBuf,
        preferred_port: Option<u16>,
        cache_gb: u64,
    ) -> Res<Self> {
        let days = StoreSource::days(&store)?;
        if days.is_empty() {
            return Err("the store holds no days yet: build the map store first".into());
        }
        let _ = prune_tile_cache(&store.join("tiles"), cache_gb << 30);

        let server = match preferred_port {
            Some(p) if p != 0 => {
                Server::http(("127.0.0.1", p)).or_else(|_| Server::http(("127.0.0.1", 0)))?
            }
            _ => Server::http(("127.0.0.1", 0))?,
        };
        let port = server
            .server_addr()
            .to_ip()
            .map(|a| a.port())
            .ok_or("web view server bound to non-IP address")?;
        let server = Arc::new(server);
        let stop = Arc::new(AtomicBool::new(false));
        let workers = (0..WORKERS)
            .map(|i| {
                let server = Arc::clone(&server);
                let renderer = Arc::clone(&renderer);
                let store = store.clone();
                let stop = Arc::clone(&stop);
                std::thread::Builder::new()
                    .name(format!("claudius-web-{i}"))
                    .spawn(move || {
                        while !stop.load(Ordering::Relaxed) {
                            match server.recv_timeout(Duration::from_millis(250)) {
                                Ok(Some(request)) => {
                                    if !stop.load(Ordering::Relaxed) {
                                        answer(request, &renderer, &store);
                                    }
                                }
                                Ok(None) => {}
                                Err(_) => break,
                            }
                        }
                    })
                    .expect("spawn claudius web worker")
            })
            .collect();

        Ok(Self {
            port,
            stop,
            server,
            workers,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.server.unblock();
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

impl Drop for WebViewServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Blocking CLI entry point matching `claudius view`.
pub fn serve_blocking(
    store: PathBuf,
    jar: &Path,
    packs: &[PathBuf],
    port: u16,
    cache_gb: u64,
    on_ready: impl FnOnce(&str),
) -> Result<(), Box<dyn std::error::Error>> {
    let days = StoreSource::days(&store)?;
    if days.is_empty() {
        return Err("the store holds no days yet: ingest snapshots first".into());
    }
    let pal = BlockPalette::from_jar_with_packs(jar, packs)?;
    prune_tile_cache(&store.join("tiles"), cache_gb << 30)?;
    let renderer = Arc::new(Renderer::new(store.clone(), pal).map_err(|e| e.to_string())?);
    let mut srv =
        WebViewServer::start(renderer, store, Some(port), cache_gb).map_err(|e| e.to_string())?;
    let url = srv.url();
    println!("serving {} days on {url}", days.len());
    on_ready(&url);
    for w in std::mem::take(&mut srv.workers) {
        let _ = w.join();
    }
    Ok(())
}

struct Reply {
    status: u16,
    mime: &'static str,
    body: Vec<u8>,
}

fn ok(mime: &'static str, body: Vec<u8>) -> Reply {
    Reply {
        status: 200,
        mime,
        body,
    }
}

fn answer(request: Request, renderer: &Renderer, store: &Path) {
    // Refuse other host names, so a web page elsewhere cannot reach the server by DNS tricks.
    let local = request.headers().iter().any(|h| {
        h.field.equiv("Host")
            && (h.value.as_str().starts_with("127.0.0.1")
                || h.value.as_str().starts_with("localhost"))
    });
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let q: HashMap<&str, &str> = query.split('&').filter_map(|p| p.split_once('=')).collect();
    let reply = if local {
        route(path, &q, renderer, store).unwrap_or_else(|e| {
            eprintln!("{url}: {e}");
            Reply {
                status: 500,
                mime: "text/plain",
                body: e.to_string().into_bytes(),
            }
        })
    } else {
        Reply {
            status: 403,
            mime: "text/plain",
            body: b"local requests only".to_vec(),
        }
    };
    let mut response = Response::from_data(reply.body).with_status_code(reply.status);
    if let Ok(h) = Header::from_bytes("Content-Type", reply.mime) {
        response = response.with_header(h);
    }
    let _ = request.respond(response);
}

fn num(q: &HashMap<&str, &str>, name: &str) -> Res<i32> {
    Ok(q.get(name)
        .ok_or_else(|| format!("missing {name}"))?
        .parse()?)
}

fn view(q: &HashMap<&str, &str>) -> Res<View> {
    let dim = q.get("dim").copied().unwrap_or("minecraft:overworld");
    let (lo, hi) = (num(q, "lo")?, num(q, "hi")?);
    if lo > hi || lo < -2048 || hi > 2047 {
        return Err("bad height range".into());
    }
    Ok(View {
        day: num(q, "d")?.try_into()?,
        base: match q.get("base") {
            Some(b) if !b.is_empty() => Some(b.parse()?),
            _ => None,
        },
        dim: dim.replace("%3A", ":"),
        lo,
        hi,
        ghost: q.get("g") == Some(&"1"),
    })
}

fn route(path: &str, q: &HashMap<&str, &str>, r: &Renderer, store: &Path) -> Res<Reply> {
    Ok(match path {
        "/" => ok("text/html; charset=utf-8", PAGE.into()),
        "/days" => {
            let days = StoreSource::days(store)?;
            ok("application/json", serde_json::to_vec(&days)?)
        }
        "/snapshots" => {
            let snaps = StoreSource::snapshot_days(store)?;
            ok("application/json", serde_json::to_vec(&snaps)?)
        }
        // Dimensions of a day and the region rectangle each one covers.
        "/dims" => {
            let dims = r.dims(num(q, "d")?.try_into()?)?;
            let mut out = serde_json::Map::new();
            for d in dims {
                out.insert(d.dim, json!([d.min_rx, d.min_rz, d.max_rx, d.max_rz]));
            }
            ok("application/json", serde_json::to_vec(&out)?)
        }
        "/tile" => {
            let (level, x, y) = (num(q, "z")?, num(q, "x")?, num(q, "y")?);
            let v = view(q)?;
            let allowed = matches!(level, -7..=0) || (v.base.is_none() && matches!(level, 2..=4));
            if !allowed || x.abs() > 100_000 || y.abs() > 100_000 {
                return Err("no such tile".into());
            }
            match r.tile(&v, level, x, y)? {
                Some(png) => ok("image/png", png),
                None => Reply {
                    status: 204,
                    mime: "image/png",
                    body: Vec::new(),
                },
            }
        }
        // The highest block (that is not air) of one column inside the view.
        "/probe" => {
            let v = view(q)?;
            let (x, z) = (num(q, "x")?, num(q, "z")?);
            let found = r.probe(&v, x, z)?;
            ok("application/json", serde_json::to_vec(&found)?)
        }
        _ => Reply {
            status: 404,
            mime: "text/plain",
            body: b"not found".to_vec(),
        },
    })
}
