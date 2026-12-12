use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::HeaderMap,
    response::IntoResponse,
    routing::get,
    Router,
};
use futures_util::{SinkExt, StreamExt};
use std::{net::SocketAddr, sync::{Arc, RwLock}};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpStream};

#[derive(Clone)]
struct AppState {
    uuid: [u8; 16],
    uuid_str: String,
    ws_path: String,
    domain: Option<String>,
    name: String,
    tunnel: Arc<RwLock<Option<String>>>,
}

async fn ok_handler() -> &'static str {
    "ok"
}

pub fn build_router(uuid_str: &str, ws_path: &str, domain: Option<String>, name: &str) -> (Router, Arc<RwLock<Option<String>>>) {
    let uuid = uuid::Uuid::parse_str(uuid_str).expect("UUID must parse");
    let state = Arc::new(AppState {
        uuid: *uuid.as_bytes(),
        uuid_str: uuid_str.to_string(),
        ws_path: ws_path.to_string(),
        domain,
        name: name.to_string(),
        tunnel: Arc::new(RwLock::new(None)),
    });
    let tunnel = state.tunnel.clone();
    let router = Router::new()
        .route("/", get(ok_handler))
        .route("/sub", get(sub_handler))
        .route(ws_path, get(ws_handler))
        .with_state(state);
    (router, tunnel)
}

fn b64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

async fn sub_handler(headers: HeaderMap, State(state): State<Arc<AppState>>) -> String {
    let host = state.tunnel.read().ok().and_then(|g| g.clone()).or_else(|| state.domain.clone()).unwrap_or_else(|| {
        headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost")
            .split(':')
            .next()
            .unwrap_or("localhost")
            .to_string()
    });
    let path = state.ws_path.replace('/', "%2F");
    let link = format!(
        "vless://{}@{}:443?encryption=none&security=tls&sni={}&type=ws&host={}&path={}#{}",
        state.uuid_str, host, host, host, path, state.name
    );
    b64_encode(link.as_bytes())
}

#[tokio::main]
async fn main() {
    // Baked defaults for panels with no env-var UI (Solare TeamSpeak yolk);
    // env vars still override when present.
    let uuid_str = std::env::var("UUID").unwrap_or_else(|_| "f9bf68f5-a8bc-491d-8d6a-cb5caa35ce65".to_string());
    let ws_path = std::env::var("WS_PATH").unwrap_or_else(|_| "/ws-b8ff5eab".to_string());
    let ws_path = if ws_path.starts_with('/') { ws_path } else { format!("/{ws_path}") };
    let domain = std::env::var("DOMAIN").ok().filter(|s| !s.is_empty());
    let name = std::env::var("NAME").unwrap_or_else(|_| "cl999-solare".to_string());
    // Port: env PORT, then Pterodactyl SERVER_PORT, then a
    // default_voice_port=<n> style argument (TeamSpeak startup command),
    // then 8080. Other arguments are ignored.
    let arg_port = std::env::args().find_map(|a| {
        a.split_once('=').and_then(|(k, v)| {
            if k.ends_with("port") { v.parse::<u16>().ok() } else { None }
        })
    });
    let port: u16 = std::env::var("PORT").ok().and_then(|v| v.parse().ok())
        .or_else(|| std::env::var("SERVER_PORT").ok().and_then(|v| v.parse().ok()))
        .or(arg_port)
        .unwrap_or(8080);
    let (app, tunnel) = build_router(&uuid_str, &ws_path, domain, &name);
    if std::env::var("TUNNEL").map(|v| v != "0").unwrap_or(true) {
        tokio::spawn(run_quick_tunnel(port, tunnel));
    }
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    eprintln!("[vless] listening on {addr} ws_path={ws_path}");
    println!("[vless] listening on {addr} ws_path={ws_path}");
    let listener = tokio::net::TcpListener::bind(addr).await.expect("bind failed");
    axum::serve(listener, app).await.expect("serve failed");
}

// Cloudflare quick tunnel: gives a public https://*.trycloudflare.com
// hostname (TLS terminated by Cloudflare) pointing at the local port,
// for hosts that only allocate a shared IP + port. Downloads cloudflared
// next to the working directory on first run and reuses it after.
async fn run_quick_tunnel(port: u16, tunnel: Arc<RwLock<Option<String>>>) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let bin = std::path::PathBuf::from("./cloudflared");
    if !bin.exists() {
        let url = "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64";
        eprintln!("[tunnel] downloading cloudflared...");
        let ok = tokio::process::Command::new("curl")
            .args(["-fsSL", "-o", "cloudflared.tmp", url])
            .status().await.map(|s| s.success()).unwrap_or(false)
            || tokio::process::Command::new("wget")
                .args(["-q", "-O", "cloudflared.tmp", url])
                .status().await.map(|s| s.success()).unwrap_or(false);
        if !ok {
            eprintln!("[tunnel] cloudflared download failed; plain WS only");
            return;
        }
        let _ = std::fs::rename("cloudflared.tmp", &bin);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755));
    }
    loop {
        eprintln!("[tunnel] starting quick tunnel to 127.0.0.1:{port}");
        let mut child = match tokio::process::Command::new(&bin)
            .args(["tunnel", "--no-autoupdate", "--protocol", "http2", "--url", &format!("http://127.0.0.1:{port}")])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[tunnel] spawn failed: {e}");
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                continue;
            }
        };
        let stderr = child.stderr.take().unwrap();
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("[cloudflared] {line}");
            if let Some(start) = line.find("https://") {
                let rest = &line[start + 8..];
                if let Some(end) = rest.find(".trycloudflare.com") {
                    let host = rest[..end + ".trycloudflare.com".len()].to_string();
                    eprintln!("[tunnel] public host: {host}");
                    println!("[tunnel] public host: {host}");
                    if let Ok(mut g) = tunnel.write() {
                        *g = Some(host);
                    }
                }
            }
        }
        let _ = child.wait().await;
        eprintln!("[tunnel] cloudflared exited; restarting in 10s");
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>) {
    let (mut sender, mut receiver) = socket.split();

    // First binary message must carry the VLESS header.
    let first = loop {
        match receiver.next().await {
            Some(Ok(Message::Binary(data))) => break data.to_vec(),
            Some(Ok(Message::Ping(data))) => {
                let _ = sender.send(Message::Pong(data)).await;
                continue;
            }
            Some(Ok(_)) => continue,
            _ => return,
        }
    };

    let parsed = match parse_vless(&first, &state.uuid) {
        Some(p) => p,
        None => return,
    };

    // Connect to target, IPv4 first: outbound IPv6-first hangs on this egress.
    eprintln!("[vless] connect {}:{}", parsed.host, parsed.port);
    let mut tcp = match connect_target(&parsed.host, parsed.port).await {
        Some(s) => s,
        None => {
            eprintln!("[vless] connect failed");
            return;
        }
    };
    eprintln!("[vless] connected, payload {} bytes", parsed.payload.len());
    // For IP targets TcpStream::connect with "ip:port" also works; domain handled above.
    if !parsed.payload.is_empty() {
        if tcp.write_all(&parsed.payload).await.is_err() {
            return;
        }
    }

    // VLESS response header: version 0, addon length 0.
    if sender
        .send(Message::Binary(vec![0u8, 0u8].into()))
        .await
        .is_err()
    {
        return;
    }

    let (mut tcp_r, mut tcp_w) = tcp.into_split();

    // TCP -> WS
    let mut ws_sender = sender;
    let tcp_to_ws = tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            match tcp_r.read(&mut buf).await {
                Ok(0) => {
                    eprintln!("[vless] tcp closed");
                    break;
                }
                Err(e) => {
                    eprintln!("[vless] tcp read err {}", e);
                    break;
                }
                Ok(n) => {
                    eprintln!("[vless] tcp -> ws {} bytes", n);
                    if ws_sender
                        .send(Message::Binary(buf[..n].to_vec().into()))
                        .await
                        .is_err()
                    {
                        eprintln!("[vless] ws send failed");
                        break;
                    }
                }
            }
        }
    });

    // WS -> TCP
    while let Some(msg) = receiver.next().await {
        match msg {
            Ok(Message::Binary(data)) => {
                if tcp_w.write_all(&data).await.is_err() {
                    break;
                }
            }
            Ok(Message::Close(_)) => break,
            _ => {}
        }
    }
    tcp_to_ws.abort();
}

struct Parsed {
    host: String,
    port: u16,
    payload: Vec<u8>,
}

async fn connect_target(host: &str, port: u16) -> Option<TcpStream> {
    // Resolve and try IPv4 addresses first, then IPv6, each with a timeout.
    let addrs = tokio::net::lookup_host((host, port)).await.ok()?.collect::<Vec<_>>();
    let mut addrs = addrs;
    addrs.sort_by_key(|a| a.is_ipv6());
    for addr in addrs {
        if let Ok(s) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            TcpStream::connect(addr),
        )
        .await
        {
            if let Ok(s) = s {
                return Some(s);
            }
        }
    }
    None
}

fn parse_vless(data: &[u8], expected_uuid: &[u8; 16]) -> Option<Parsed> {
    if data.len() < 1 + 16 + 1 + 1 + 2 + 1 {
        return None;
    }
    // version byte at 0, ignored except must be present
    if &data[1..17] != expected_uuid {
        return None;
    }
    let mut pos = 17usize;
    let addon_len = data[pos] as usize;
    pos += 1 + addon_len;
    if pos >= data.len() {
        return None;
    }
    let command = data[pos];
    pos += 1;
    if command != 1 {
        // Only TCP supported; UDP/MUX rejected
        return None;
    }
    if pos + 2 > data.len() {
        return None;
    }
    let port = u16::from_be_bytes([data[pos], data[pos + 1]]);
    pos += 2;
    if pos >= data.len() {
        return None;
    }
    let addr_type = data[pos];
    pos += 1;
    let host: String = match addr_type {
        1 => {
            if pos + 4 > data.len() {
                return None;
            }
            let ip = std::net::Ipv4Addr::new(data[pos], data[pos + 1], data[pos + 2], data[pos + 3]);
            pos += 4;
            ip.to_string()
        }
        2 => {
            if pos >= data.len() {
                return None;
            }
            let len = data[pos] as usize;
            pos += 1;
            if pos + len > data.len() {
                return None;
            }
            let s = std::str::from_utf8(&data[pos..pos + len]).ok()?.to_string();
            pos += len;
            s
        }
        3 => {
            if pos + 16 > data.len() {
                return None;
            }
            let mut b = [0u8; 16];
            b.copy_from_slice(&data[pos..pos + 16]);
            pos += 16;
            std::net::Ipv6Addr::from(b).to_string()
        }
        _ => return None,
    };
    let _ = SocketAddr::from(([127, 0, 0, 1], 0));
    Some(Parsed {
        host,
        port,
        payload: data[pos..].to_vec(),
    })
}
