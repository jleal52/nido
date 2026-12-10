//! Navegadores de punta a punta: una extensión de mentira (cliente WebSocket en Rust) que se
//! empareja y conecta como la web de nido —canal cifrado directo por `/api/v1/e2e`, Noise con
//! AES-GCM en los modos 3 y 4, y el túnel de flujos— y abre por el túnel el WebSocket
//! `/api/v1/browser` con el token de su emparejamiento. Por el hub los bytes son los mismos (los
//! atiende el mismo `e2e::serve`). Y dos nidos en el mismo proceso para llamar a un navegador de
//! otro equipo (`MODE_PEER`, con `set_peer_link` en vez del hub).

#![cfg(unix)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use futures_util::{SinkExt, StreamExt};
use nido::browser::Timings;
use nido::client::Api;
use nido::e2e::{self, Host};
use nido::group::Member;
use nido::launch::{Launcher, Paths};
use nido::registry::Session;
use nido::server::{self, AppState};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn paths(root: &Path) -> Paths {
    Paths {
        runtime: root.join("run"),
        data: root.join("data"),
        state: root.join("state"),
        config: root.join("config"),
        home: root.join("home"),
        server: None,
    }
}

/// Un nido de prueba que escucha en loopback, con los flujos del túnel a su propia API.
async fn nido(root: &Path) -> (Arc<AppState>, SocketAddr) {
    nido_with(root, Some(TOKEN)).await
}

/// Lo mismo, con otro token (o sin ninguno: `--no-auth`).
async fn nido_with(root: &Path, token: Option<&str>) -> (Arc<AppState>, SocketAddr) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut p = paths(root);
    p.server = Some(addr);
    let st = AppState::new(p, Launcher::Detached, token.map(str::to_owned), true).unwrap();
    st.tunnel_addr.set(addr).unwrap();
    server::serve_browsers(st.clone()).await.unwrap();
    {
        let st = st.clone();
        tokio::spawn(async move {
            let app = server::router(st).into_make_service_with_connect_info::<SocketAddr>();
            axum::serve(listener, app).await.unwrap()
        });
    }
    (st, addr)
}

async fn request(
    addr: SocketAddr,
    token: &str,
    method: &'static str,
    path: &str,
    session: Option<&str>,
    body: Option<Value>,
) -> (u16, Value) {
    let (path, token, session) = (
        path.to_owned(),
        token.to_owned(),
        session.map(str::to_owned),
    );
    tokio::task::spawn_blocking(move || {
        let api = Api {
            addr,
            token: Some(token),
        };
        let headers: Vec<(&str, &str)> = session
            .as_deref()
            .map(|s| vec![("X-Nido-Session", s)])
            .unwrap_or_default();
        api.request_with(
            method,
            &path,
            body.as_ref(),
            &headers,
            Some(Duration::from_secs(60)),
        )
        .unwrap()
    })
    .await
    .unwrap()
}

/// Una sesión (sin Claude de verdad) en el registro, para llamar como ella.
async fn session(st: &AppState, name: &str) -> String {
    let s = Session {
        id: nido::registry::new_id(),
        name: name.into(),
        cwd: "/tmp".into(),
        argv: vec!["true".into()],
        env: vec![],
        autostart: false,
        created: 0,
        claude: None,
        folder: None,
        finished: 0,
        stopped: 0,
        seen: 0,
        opened_by: None,
        alerts: vec![],
        provider: None,
        privileged: false,
        browser: None,
    };
    st.registry.lock().await.add(s).unwrap().id
}

/// Lo que contesta a un navegador fuera de su WebSocket: 401 o 403 (`guard`, según el token) o
/// 404 (su escucha no tiene más rutas). Nunca lo que hay detrás.
fn refused(code: u16) -> bool {
    matches!(code, 401 | 403 | 404)
}

fn param<'a>(uri: &'a str, k: &str) -> &'a str {
    uri.split(['?', '&'])
        .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
        .unwrap_or_else(|| panic!("sin {k} en {uri}"))
}

/// El dispositivo de la extensión: su clave Noise.
struct Device {
    kp: snow::Keypair,
}

fn builder(pattern: &'static str) -> snow::Builder<'static> {
    snow::Builder::new(pattern.parse().unwrap())
}

impl Device {
    fn new() -> Self {
        Self {
            kp: builder(e2e::CONNECT_WEB).generate_keypair().unwrap(),
        }
    }

    /// Empareja con el código por `ws://<addr>/api/v1/e2e` (modo 3); lo que contesta nido.
    async fn pair(&self, addr: SocketAddr, uri: &str) -> Option<Value> {
        let key = B64URL.decode(param(uri, "k")).unwrap();
        let psk: [u8; 32] = B64URL.decode(param(uri, "s")).unwrap().try_into().unwrap();
        let mut hs = builder(e2e::PAIR_WEB)
            .local_private_key(&self.kp.private)
            .unwrap()
            .remote_public_key(&key)
            .unwrap()
            .psk(1, &psk)
            .unwrap()
            .prologue(e2e::PROLOGUE)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut m = vec![0u8; 65535];
        let n = hs
            .write_message(br#"{"name":"Chrome de la extension","push":null}"#, &mut m)
            .unwrap();
        let mut first = vec![e2e::MODE_PAIR_WEB];
        first.extend_from_slice(&m[..n]);
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/e2e"))
            .await
            .unwrap();
        ws.send(Message::Binary(first.into())).await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .ok()??
            .ok()?;
        let Message::Binary(reply) = reply else {
            return None;
        };
        let mut p = vec![0u8; 65535];
        let n = hs.read_message(&reply, &mut p).ok()?;
        serde_json::from_slice(&p[..n]).ok()
    }

    /// Conecta por `ws://<addr>/api/v1/e2e` (modo 4) y deja el túnel abierto.
    async fn connect(&self, addr: SocketAddr, nido_key: &[u8]) -> Option<Tunnel> {
        let mut hs = builder(e2e::CONNECT_WEB)
            .local_private_key(&self.kp.private)
            .unwrap()
            .remote_public_key(nido_key)
            .unwrap()
            .prologue(e2e::PROLOGUE)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut m = vec![0u8; 65535];
        let n = hs.write_message(br#"{"push":null}"#, &mut m).unwrap();
        let mut first = vec![e2e::MODE_CONNECT_WEB];
        first.extend_from_slice(&m[..n]);
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/e2e"))
            .await
            .unwrap();
        ws.send(Message::Binary(first.into())).await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .ok()??
            .ok()?;
        let Message::Binary(reply) = reply else {
            return None;
        };
        let mut p = vec![0u8; 65535];
        hs.read_message(&reply, &mut p).ok()?;
        Some(Tunnel::start(ws, hs.into_transport_mode().unwrap()))
    }
}

/// El túnel de flujos sobre el canal cifrado: cada flujo es un `DuplexStream` por el que se habla
/// HTTP (o WebSocket) con la API de nido.
struct Tunnel {
    open: mpsc::Sender<(u32, mpsc::Sender<Vec<u8>>)>,
    out: mpsc::Sender<Vec<u8>>,
    next: std::sync::atomic::AtomicU32,
}

impl Tunnel {
    fn start(
        ws: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        mut noise: snow::TransportState,
    ) -> Self {
        let (open, mut open_rx) = mpsc::channel::<(u32, mpsc::Sender<Vec<u8>>)>(8);
        let (out, mut out_rx) = mpsc::channel::<Vec<u8>>(64);
        tokio::spawn(async move {
            let (mut tx, mut rx) = ws.split();
            let mut flows = std::collections::HashMap::<u32, mpsc::Sender<Vec<u8>>>::new();
            let mut plain = vec![0u8; 65535];
            let mut cipher = vec![0u8; 65535];
            loop {
                tokio::select! {
                    Some((id, w)) = open_rx.recv() => { flows.insert(id, w); }
                    Some(f) = out_rx.recv() => {
                        let n = noise.write_message(&f, &mut cipher).unwrap();
                        if tx.send(Message::Binary(cipher[..n].to_vec().into())).await.is_err() {
                            break;
                        }
                    }
                    m = rx.next() => {
                        let Some(Ok(Message::Binary(m))) = m else { break };
                        let Ok(n) = noise.read_message(&m, &mut plain) else { break };
                        let Some((kind, flow, data)) = e2e::parse_frame(&plain[..n]) else { break };
                        match kind {
                            e2e::FRAME_DATA => {
                                if let Some(w) = flows.get(&flow) {
                                    let _ = w.send(data.to_vec()).await;
                                }
                            }
                            e2e::FRAME_CLOSE => { flows.remove(&flow); }
                            _ => {}
                        }
                    }
                }
            }
        });
        Self {
            open,
            out,
            next: std::sync::atomic::AtomicU32::new(1),
        }
    }

    /// Un flujo nuevo, como una conexión TCP a la API de nido.
    async fn flow(&self) -> DuplexStream {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (mine, theirs) = tokio::io::duplex(1 << 20);
        let (w_tx, mut w_rx) = mpsc::channel::<Vec<u8>>(64);
        self.open.send((id, w_tx)).await.unwrap();
        self.out
            .send(e2e::frame(e2e::FRAME_OPEN, id, &[]))
            .await
            .unwrap();
        let (mut rd, mut wr) = tokio::io::split(mine);
        tokio::spawn(async move {
            while let Some(d) = w_rx.recv().await {
                if wr.write_all(&d).await.is_err() {
                    break;
                }
            }
            let _ = wr.shutdown().await;
        });
        let out = self.out.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; e2e::MAX_CHUNK];
            loop {
                match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if out
                            .send(e2e::frame(e2e::FRAME_DATA, id, &buf[..n]))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            }
            let _ = out.send(e2e::frame(e2e::FRAME_CLOSE, id, &[])).await;
        });
        theirs
    }

    /// Una petición HTTP/1.0 por un flujo: el código de la respuesta.
    async fn http(&self, method: &str, path: &str, token: Option<&str>) -> u16 {
        let mut s = self.flow().await;
        let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
        let req = format!(
            "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n{auth}Content-Length: 0\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut raw))
            .await
            .unwrap()
            .unwrap();
        let text = String::from_utf8_lossy(&raw);
        text.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// El WebSocket `/api/v1/browser` por un flujo, con este token.
    async fn browser_ws(&self, token: &str) -> Result<Ws, String> {
        let s = self.flow().await;
        let mut req = "ws://127.0.0.1/api/v1/browser"
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse().unwrap());
        let (ws, _) = tokio_tungstenite::client_async(req, s)
            .await
            .map_err(|e| e.to_string())?;
        Ok(ws)
    }
}

type Ws = tokio_tungstenite::WebSocketStream<DuplexStream>;

/// La extensión de mentira, ya conectada: contesta los `tool_call` según la herramienta y apunta
/// todo lo que recibe.
struct Extension {
    seen: Arc<Mutex<Vec<Value>>>,
    send: mpsc::UnboundedSender<Message>,
    closed: Arc<tokio::sync::Notify>,
    welcome: Value,
}

const TOOLS: &str = r#"[
    {"name": "navigate", "description": "Go to a URL", "inputSchema": {"type": "object",
        "properties": {"url": {"type": "string"}}, "required": ["url"]}},
    {"name": "computer", "description": "Mouse, keyboard, screenshots", "inputSchema":
        {"type": "object", "properties": {"action": {"type": "string"}}}},
    {"name": "focus_window", "description": "internal", "inputSchema": {"type": "object"}}
]"#;

impl Extension {
    async fn start(ws: Ws, tools: bool) -> Self {
        let list = tools.then(|| serde_json::from_str(TOOLS).unwrap());
        Self::start_as(ws, "0.1.0", list).await
    }

    /// Con esa versión en el `hello` y, si se da, esa lista de herramientas.
    async fn start_as(mut ws: Ws, version: &str, tools: Option<Value>) -> Self {
        ws.send(Message::Text(
            json!({"type": "hello", "browser_id": "id-de-la-extension", "name": "Chrome",
                "os": "linux", "ua": "prueba", "version": version})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let welcome = match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str::<Value>(&t).unwrap(),
            other => panic!("sin welcome: {other:?}"),
        };
        if let Some(list) = tools {
            ws.send(Message::Text(
                json!({"type": "tool_list", "tools": list})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(tokio::sync::Notify::new());
        let (send, mut send_rx) = mpsc::unbounded_channel::<Message>();
        let (mut tx, mut rx) = ws.split();
        tokio::spawn(async move {
            while let Some(m) = send_rx.recv().await {
                if tx.send(m).await.is_err() {
                    break;
                }
            }
        });
        {
            let (seen, closed, send) = (seen.clone(), closed.clone(), send.clone());
            tokio::spawn(async move {
                while let Some(Ok(m)) = rx.next().await {
                    let Message::Text(t) = m else {
                        if matches!(m, Message::Close(_)) {
                            break;
                        }
                        continue;
                    };
                    let v: Value = serde_json::from_str(&t).unwrap();
                    seen.lock().unwrap().push(v.clone());
                    if v["type"] == "tool_call" {
                        let send = send.clone();
                        tokio::spawn(answer(v, send));
                    }
                }
                closed.notify_waiters();
                closed.notify_one();
            });
        }
        Self {
            seen,
            send,
            closed,
            welcome,
        }
    }

    fn seen(&self, kind: &str) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["type"] == kind)
            .cloned()
            .collect()
    }

    async fn wait_for(&self, kind: &str, n: usize) -> Vec<Value> {
        for _ in 0..200 {
            let s = self.seen(kind);
            if s.len() >= n {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no llegan {n} «{kind}»: {:?}", self.seen.lock().unwrap());
    }
}

/// Lo que contesta la extensión de mentira a cada herramienta.
async fn answer(call: Value, send: mpsc::UnboundedSender<Message>) {
    let id = call["id"].clone();
    let input = &call["input"];
    let reply = |content: Value, is_error: bool| {
        Message::Text(
            json!({"type": "tool_result", "id": id, "content": content, "is_error": is_error})
                .to_string()
                .into(),
        )
    };
    let text = |t: String| json!([{"type": "text", "text": t}]);
    let msg = match call["tool"].as_str().unwrap() {
        "navigate" => reply(text(format!("fui a {}", input["url"])), false),
        "focus_window" => reply(text("al frente".into()), false),
        "fails" => reply(text("sin pestaña".into()), true),
        // Nunca contesta.
        "slow" => return,
        "delay" => {
            let ms = input["ms"].as_u64().unwrap();
            tokio::time::sleep(Duration::from_millis(ms)).await;
            reply(text("ya".into()), false)
        }
        "huge" => reply(text("x".repeat(nido::browser::MAX_RESULT + 10)), false),
        "computer" => {
            let size = input["size"].as_u64().unwrap_or(10) as usize;
            let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            reply(
                json!([{"type": "image", "data": B64.encode(data), "mimeType": "image/jpeg"}]),
                false,
            )
        }
        // Devuelve el tamaño y la huella de lo que le llegó.
        "echo" => reply(text(format!("{}", input.to_string().len())), false),
        other => reply(text(format!("no sé {other}")), true),
    };
    let _ = send.send(msg);
}

/// Empareja una extensión con `st` y la conecta por el canal directo; su id en nido.
async fn paired_extension(
    st: &Arc<AppState>,
    addr: SocketAddr,
    tools: bool,
) -> (Device, String, String, Tunnel, Extension) {
    let (code, r) = request(
        addr,
        TOKEN,
        "POST",
        "/api/v1/browsers/pair",
        None,
        Some(json!({"name": "Chrome casa"})),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    let uri = r["uri"].as_str().unwrap().to_owned();
    let dev = Device::new();
    let paired = dev.pair(addr, &uri).await.expect("empareja");
    let token = paired["token"].as_str().unwrap().to_owned();
    let tunnel = dev
        .connect(addr, &st.identity().public)
        .await
        .expect("conecta");
    let ws = tunnel.browser_ws(&token).await.expect("websocket");
    let ext = Extension::start(ws, tools).await;
    let id = ext.welcome["browser_id"].as_str().unwrap().to_owned();
    (dev, token, id, tunnel, ext)
}

async fn call(
    addr: SocketAddr,
    session: &str,
    tool: &str,
    input: Value,
    call_id: Option<&str>,
) -> (u16, Value) {
    request(
        addr,
        TOKEN,
        "POST",
        "/api/v1/browsers/call",
        Some(session),
        Some(json!({"tool": tool, "input": input, "call": call_id})),
    )
    .await
}

async fn wait_until(mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no llega a pasar");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_pairs_connects_and_is_driven_on_its_machine() {
    let _limit = nido::watchdog::limit(Duration::from_secs(120));
    let tmp = tempfile::tempdir().unwrap();
    let (st, addr) = nido(tmp.path()).await;

    // El código: el formato de `nido pair` y, en `l`, dónde escucha este nido (JSON).
    let (_, r) = request(addr, TOKEN, "POST", "/api/v1/browsers/pair", None, None).await;
    let uri = r["uri"].as_str().unwrap();
    let l: Vec<String> = serde_json::from_slice(&B64URL.decode(param(uri, "l")).unwrap()).unwrap();
    assert_eq!(l, [format!("ws://{addr}")]);
    assert_eq!(
        B64URL.decode(param(uri, "k")).unwrap(),
        st.identity().public
    );

    let (_dev, token, id, tunnel, ext) = paired_extension(&st, addr, true).await;
    // Emparejado con alcance «browser», con el nombre de `nido browser pair --name`, en el grupo
    // como navegador y no como dispositivo (con el que entraría por otro equipo).
    let (_, phones) = request(addr, TOKEN, "GET", "/api/v1/phones", None, None).await;
    let p = &phones.as_array().unwrap()[0];
    assert_eq!(
        (p["scope"].as_str(), p["name"].as_str()),
        (Some("browser"), Some("Chrome casa"))
    );
    assert_eq!(p["id"], id.as_str());
    let g = st.group.snapshot();
    assert!(g.devices.is_empty(), "{:?}", g.devices);
    assert_eq!(g.browsers.len(), 1);
    assert_eq!(g.browsers[0].id, id);
    assert_eq!(ext.welcome["type"], "welcome");
    assert!(ext.welcome["machine"].is_string() && ext.welcome["group"].is_array());

    // El alcance: por su túnel solo llega a `/api/v1/browser` (lo demás no existe en su
    // escucha), y con su token tampoco directamente.
    for path in [
        "/api/v1/sessions",
        "/api/v1/phones",
        "/api/v1/board/keys",
        "/api/v1/browsers",
    ] {
        assert!(
            refused(tunnel.http("GET", path, Some(&token)).await),
            "{path}"
        );
        assert!(refused(tunnel.http("GET", path, None).await), "{path}");
        assert!(
            refused(tunnel.http("GET", path, Some(TOKEN)).await),
            "{path}"
        );
        let (code, _) = request(addr, &token, "GET", path, None, None).await;
        assert_eq!(code, 403, "{path}");
    }
    for (method, path) in [
        ("POST", "/api/v1/browsers/pair"),
        ("POST", "/api/v1/mcp/send"),
        ("DELETE", "/api/v1/phones/me"),
    ] {
        assert!(
            refused(tunnel.http(method, path, Some(&token)).await),
            "{path}"
        );
    }
    // Y su WebSocket no admite otro token (ni el de la consola).
    assert!(tunnel.browser_ws(TOKEN).await.is_err());
    assert!(tunnel.browser_ws("ffff").await.is_err());

    // La lista de herramientas llega y se guarda.
    let mut hash = String::new();
    for _ in 0..100 {
        let (_, t) = request(addr, TOKEN, "GET", "/api/v1/browsers/tools", None, None).await;
        if t["tools"].as_array().is_some_and(|a| a.len() == 3) {
            hash = t["hash"].as_str().unwrap().to_owned();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!hash.is_empty());
    assert!(tmp.path().join("data/browser_tools.json").exists());
    assert_eq!(st.group.browser_tools().unwrap().hash, hash);

    // Una sesión lo usa: es el único conectado.
    let sid = session(&st, "proyecto").await;
    let (_, list) = request(addr, TOKEN, "GET", "/api/v1/browsers", Some(&sid), None).await;
    let b = &list["browsers"][0];
    assert_eq!(
        (b["connected"].as_bool(), b["selected"].as_bool()),
        (Some(true), Some(true))
    );
    let (code, r) = call(
        addr,
        &sid,
        "navigate",
        json!({"url": "https://example.invalid"}),
        None,
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["content"][0]["text"], "fui a \"https://example.invalid\"");
    assert_eq!(r["is_error"], false);
    let calls = ext.wait_for("tool_call", 1).await;
    assert!(
        calls[0]["session"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/{sid}"))
    );
    assert_eq!(calls[0]["session_name"], "proyecto");
    // Un error de la extensión pasa tal cual.
    let (code, r) = call(addr, &sid, "fails", json!({}), None).await;
    assert_eq!((code, r["is_error"].as_bool()), (200, Some(true)));

    // ping → pong.
    ext.send
        .send(Message::Text(r#"{"type":"ping"}"#.into()))
        .unwrap();
    ext.wait_for("pong", 1).await;

    // Más de 8 MB: error para la sesión, y la conexión sigue.
    let (code, r) = call(addr, &sid, "huge", json!({}), None).await;
    assert_eq!(code, 413, "{r}");
    assert!(r["error"].as_str().unwrap().contains("8 MB"));
    let (code, _) = call(
        addr,
        &sid,
        "navigate",
        json!({"url": "https://a.invalid"}),
        None,
    )
    .await;
    assert_eq!(code, 200);

    // El plazo: vence, error a la sesión y `cancel` a la extensión.
    st.browsers.set_timings(Timings {
        call: Duration::from_millis(300),
        ..Timings::default()
    });
    let (code, r) = call(addr, &sid, "slow", json!({}), None).await;
    assert_eq!(code, 504, "{r}");
    let slow_id = ext.seen("tool_call").last().unwrap()["id"].clone();
    let cancels = ext.wait_for("cancel", 1).await;
    assert_eq!(cancels[0]["id"], slow_id);
    st.browsers.set_timings(Timings::default());

    // La sesión se interrumpe: `cancel` a la extensión.
    let before = ext.seen("tool_call").len();
    let s1 = sid.clone();
    let waiting =
        tokio::spawn(async move { call(addr, &s1, "slow", json!({}), Some("c-1")).await });
    wait_until(|| ext.seen("tool_call").len() > before).await;
    let (_, r) = request(
        addr,
        TOKEN,
        "POST",
        "/api/v1/browsers/cancel",
        Some(&sid),
        Some(json!({"call": "c-1"})),
    )
    .await;
    assert_eq!(r["cancelled"], true);
    let (code, _) = waiting.await.unwrap();
    assert_eq!(code, 409);
    let cancels = ext.wait_for("cancel", 2).await;
    assert_eq!(
        cancels[1]["id"],
        ext.seen("tool_call").last().unwrap()["id"]
    );
    // Otra sesión no puede cancelar las llamadas de esta.
    let other = session(&st, "otra").await;
    let (_, r) = request(
        addr,
        TOKEN,
        "POST",
        "/api/v1/browsers/cancel",
        Some(&other),
        Some(json!({"call": "c-1"})),
    )
    .await;
    assert_eq!(r["cancelled"], false);

    // switch_browser: `focus_window` a la extensión, y queda elegido.
    let (code, r) = request(
        addr,
        TOKEN,
        "POST",
        "/api/v1/browsers/select",
        Some(&sid),
        Some(json!({"browser": "chrome casa", "focus": true})),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["focus"]["content"][0]["text"], "al frente");
    assert_eq!(
        st.registry
            .lock()
            .await
            .get(&sid)
            .unwrap()
            .browser
            .as_deref(),
        Some(id.as_str())
    );

    // Al borrar la sesión, `session_closed`.
    let (code, _) = request(
        addr,
        TOKEN,
        "DELETE",
        &format!("/api/v1/sessions/{sid}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, 200);
    let closed = ext.wait_for("session_closed", 1).await;
    assert!(
        closed[0]["session"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/{sid}"))
    );

    // Una segunda conexión del mismo navegador: la vieja se cierra y manda la nueva.
    let ws2 = tunnel.browser_ws(&token).await.unwrap();
    let ext2 = Extension::start(ws2, false).await;
    tokio::time::timeout(Duration::from_secs(5), ext.closed.notified())
        .await
        .expect("la vieja se cierra");
    let s2 = session(&st, "tercera").await;
    let (code, _) = call(
        addr,
        &s2,
        "navigate",
        json!({"url": "https://b.invalid"}),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(ext2.seen("tool_call").len(), 1);

    // Sin nada en `idle`, la conexión está muerta.
    st.browsers.set_timings(Timings {
        idle: Duration::from_millis(400),
        ..Timings::default()
    });
    let ws3 = tunnel.browser_ws(&token).await.unwrap();
    let ext3 = Extension::start(ws3, false).await;
    tokio::time::timeout(Duration::from_secs(5), ext3.closed.notified())
        .await
        .expect("se da por muerta");
    wait_until(|| !st.browsers.connected(&id)).await;
    // Elegido y desconectado: error claro, sin cambiar a otro.
    st.registry
        .lock()
        .await
        .update(&s2, |s| s.browser = Some(id.clone()))
        .unwrap();
    let (code, r) = call(
        addr,
        &s2,
        "navigate",
        json!({"url": "https://c.invalid"}),
        None,
    )
    .await;
    assert_eq!(code, 409, "{r}");
    assert!(
        r["error"].as_str().unwrap().contains("is not connected"),
        "{r}"
    );
    st.browsers.set_timings(Timings::default());

    // Quitado: `unauthorized` y fuera; ya no entra.
    let ws4 = tunnel.browser_ws(&token).await.unwrap();
    let ext4 = Extension::start(ws4, false).await;
    let (code, _) = request(
        addr,
        TOKEN,
        "DELETE",
        &format!("/api/v1/browsers/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, 204);
    let errs = ext4.wait_for("error", 1).await;
    assert_eq!(errs[0]["code"], "unauthorized");
    tokio::time::timeout(Duration::from_secs(5), ext4.closed.notified())
        .await
        .expect("cerrada");
    let (_, list) = request(addr, TOKEN, "GET", "/api/v1/browsers", None, None).await;
    assert_eq!(list["browsers"], json!([]));
    assert!(st.group.snapshot().browsers[0].removed);
    let (code, r) = call(addr, &s2, "navigate", json!({}), None).await;
    assert_eq!(code, 404, "{r}");
    assert!(
        r["error"].as_str().unwrap().contains("no longer paired"),
        "{r}"
    );
    // Sin ninguno en el grupo, cómo emparejar.
    let s3 = session(&st, "cuarta").await;
    let (code, r) = call(addr, &s3, "navigate", json!({}), None).await;
    assert_eq!(code, 404, "{r}");
    assert!(
        r["error"].as_str().unwrap().contains("nido browser pair"),
        "{r}"
    );
}

fn hub_id(st: &AppState, id: &str) {
    st.hub.status.send_modify(|s| {
        s.url = Some("wss://hub.invalid".into());
        s.id = Some(id.into());
        s.connected = true;
    });
}

/// Un navegador en el equipo B, manejado por una sesión del equipo A.
#[tokio::test(flavor = "multi_thread")]
async fn a_browser_on_another_machine_is_driven_through_jobs() {
    let _limit = nido::watchdog::limit(Duration::from_secs(120));
    let tmp = tempfile::tempdir().unwrap();
    let (a, a_addr) = nido(&tmp.path().join("a")).await;
    let (b, b_addr) = nido(&tmp.path().join("b")).await;
    hub_id(&a, "a-id");
    hub_id(&b, "b-id");
    let member = |id: &str, st: &AppState, name: &str| Member {
        id: id.into(),
        key: B64.encode(st.identity().public),
        name: name.into(),
        at: 0,
        removed: false,
    };
    let (ma, mb) = (
        member("a-id", &a, "equipo-a"),
        member("b-id", &b, "equipo-b"),
    );
    for st in [&a, &b] {
        st.group.add_member(&ma.id, &ma.key, &ma.name);
        st.group.add_member(&mb.id, &mb.key, &mb.name);
    }
    // A llega a B (y B a A) como por el canal: el JSON de ida y el de vuelta. Se cuentan los
    // métodos que pasan.
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let link =
        |to: Arc<AppState>, from: Member, methods: Arc<Mutex<Vec<String>>>| -> server::PeerLink {
            Box::new(move |_m: Member, method: String, params: Value| {
                let (to, from, methods) = (to.clone(), from.clone(), methods.clone());
                Box::pin(async move {
                    methods.lock().unwrap().push(method.clone());
                    // Un fallo pasajero, cuando la prueba lo pide.
                    if FAIL_NEXT
                        .lock()
                        .unwrap()
                        .take_if(|m| *m == method)
                        .is_some()
                    {
                        return Err((502, e2e::NO_PEER.to_owned()));
                    }
                    let params = serde_json::from_str(&params.to_string()).unwrap();
                    let r = nido::mcp_api::peer_call(&to, &from, &method, params).await;
                    // Lo que vuelve también cabe en un mensaje.
                    if let Ok(v) = &r {
                        assert!(
                            json!({"ok": v}).to_string().len() <= e2e::PEER_ROOM,
                            "{method}"
                        );
                    }
                    r
                })
            })
        };
    assert!(a.set_peer_link(link(b.clone(), ma.clone(), methods.clone())));
    assert!(b.set_peer_link(link(a.clone(), mb.clone(), methods.clone())));

    let (_dev, _token, id, _tunnel, ext) = paired_extension(&b, b_addr, true).await;
    // Lo que sabe B llega a A con la sincronización del grupo (aquí, a mano).
    wait_until(|| b.group.browser_tools().is_some()).await;
    a.group.merge(&b.group.snapshot());

    let sid = session(&a, "proyecto").await;
    let (_, list) = request(a_addr, TOKEN, "GET", "/api/v1/browsers", Some(&sid), None).await;
    let l = list["browsers"].as_array().unwrap();
    assert_eq!(l.len(), 1, "{list}");
    assert_eq!(l[0]["id"], id.as_str());
    assert_eq!(l[0]["machine"], "equipo-b");
    assert_eq!(l[0]["connected"], true);

    // La lista de herramientas, de B.
    let (_, t) = request(a_addr, TOKEN, "GET", "/api/v1/browsers/tools", None, None).await;
    assert_eq!(t["tools"].as_array().unwrap().len(), 3, "{t}");
    assert_eq!(
        t["hash"].as_str(),
        Some(b.browsers.tools().unwrap().hash.as_str())
    );

    // Una llamada: la sesión llega como la de A, por su id en el grupo.
    let (code, r) = call(
        a_addr,
        &sid,
        "navigate",
        json!({"url": "https://example.invalid"}),
        None,
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["content"][0]["text"], "fui a \"https://example.invalid\"");
    let calls = ext.wait_for("tool_call", 1).await;
    assert_eq!(calls[0]["session"], format!("a-id/{sid}"));
    assert_eq!(calls[0]["session_name"], "proyecto");

    // Un resultado que no cabe en un mensaje: a trozos.
    let size = 300_000;
    let (code, r) = call(
        a_addr,
        &sid,
        "computer",
        json!({"action": "screenshot", "size": size}),
        None,
    )
    .await;
    assert_eq!(code, 200);
    let data = B64
        .decode(r["content"][0]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(data.len(), size);
    assert!(data.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8));
    assert!(
        methods
            .lock()
            .unwrap()
            .iter()
            .filter(|m| *m == "browser_chunk")
            .count()
            >= 8
    );

    // Una entrada que no cabe: a trozos antes de la llamada.
    let big = "y".repeat(200_000);
    let input = json!({"imageId": "img-1", "blob": big});
    let (code, r) = call(a_addr, &sid, "echo", input.clone(), None).await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["content"][0]["text"], input.to_string().len().to_string());
    assert!(
        methods
            .lock()
            .unwrap()
            .iter()
            .filter(|m| *m == "browser_put")
            .count()
            >= 5
    );

    // Más de lo que retiene B: se sigue con `browser_wait`.
    b.browsers.set_timings(Timings {
        peer_hold: Duration::from_millis(100),
        ..Timings::default()
    });
    let waits = methods
        .lock()
        .unwrap()
        .iter()
        .filter(|m| *m == "browser_wait")
        .count();
    let (code, r) = call(a_addr, &sid, "delay", json!({"ms": 600}), None).await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["content"][0]["text"], "ya");
    let now = methods
        .lock()
        .unwrap()
        .iter()
        .filter(|m| *m == "browser_wait")
        .count();
    assert!(now >= waits + 3, "{now} {waits}");

    // Un error de B (de nido) llega con su código.
    let (code, _) = call(a_addr, &sid, "huge", json!({}), None).await;
    assert_eq!(code, 413);

    // La sesión se interrumpe: `browser_cancel` y `cancel` a la extensión.
    let before = ext.seen("tool_call").len();
    let s2 = sid.clone();
    let waiting =
        tokio::spawn(async move { call(a_addr, &s2, "slow", json!({}), Some("c-9")).await });
    wait_until(|| ext.seen("tool_call").len() > before).await;
    let (_, r) = request(
        a_addr,
        TOKEN,
        "POST",
        "/api/v1/browsers/cancel",
        Some(&sid),
        Some(json!({"call": "c-9"})),
    )
    .await;
    assert_eq!(r["cancelled"], true);
    let (code, _) = waiting.await.unwrap();
    assert_eq!(code, 409);
    let cancels = ext.wait_for("cancel", 1).await;
    assert_eq!(
        cancels[0]["id"],
        ext.seen("tool_call").last().unwrap()["id"]
    );
    assert!(
        methods
            .lock()
            .unwrap()
            .iter()
            .any(|m| m == "browser_cancel")
    );

    // Un trabajo no se puede leer desde otro equipo que no lo pidió.
    let stranger = Member {
        id: "c-id".into(),
        key: B64.encode([9u8; 32]),
        name: "otro".into(),
        at: 0,
        removed: false,
    };
    let r = nido::mcp_api::peer_call(&b, &stranger, "browser_wait", json!({"job": "x"})).await;
    assert_eq!(r.unwrap_err().0, 404);

    // Elegir por nombre desde A.
    let (code, r) = request(
        a_addr,
        TOKEN,
        "POST",
        "/api/v1/browsers/select",
        Some(&sid),
        Some(json!({"browser": "Chrome casa"})),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["selected"]["connected"], true, "{r}");
    // Un fallo pasajero de B al preguntar quién está conectado no deja el elegido sin usar.
    *FAIL_NEXT.lock().unwrap() = Some("browser_list".into());
    let (_, list) = request(a_addr, TOKEN, "GET", "/api/v1/browsers", Some(&sid), None).await;
    assert!(list["browsers"][0]["error"].is_string(), "{list}");
    let (code, r) = call(
        a_addr,
        &sid,
        "navigate",
        json!({"url": "https://e.invalid"}),
        None,
    )
    .await;
    assert_eq!(code, 200, "{r}");
    // Elegido: las llamadas van directas a B, sin preguntar al grupo quién está conectado.
    methods.lock().unwrap().clear();
    let (code, _) = call(
        a_addr,
        &sid,
        "navigate",
        json!({"url": "https://d.invalid"}),
        None,
    )
    .await;
    assert_eq!(code, 200);
    let seen = methods.lock().unwrap().clone();
    assert!(!seen.iter().any(|m| m == "browser_list"), "{seen:?}");

    // Al borrar la sesión en A, `session_closed` en el navegador de B.
    let (code, _) = request(
        a_addr,
        TOKEN,
        "DELETE",
        &format!("/api/v1/sessions/{sid}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, 200);
    let closed = ext.wait_for("session_closed", 1).await;
    assert_eq!(closed[0]["session"], format!("a-id/{sid}"));

    // Renombrarlo y quitarlo desde A: B lo aplica al enterarse.
    let (code, _) = request(
        a_addr,
        TOKEN,
        "PATCH",
        &format!("/api/v1/browsers/{id}"),
        None,
        Some(json!({"name": "Portátil"})),
    )
    .await;
    assert_eq!(code, 204);
    b.group.merge(&a.group.snapshot());
    nido::browser::reconcile(&b);
    let (_, phones) = request(b_addr, TOKEN, "GET", "/api/v1/phones", None, None).await;
    assert_eq!(phones[0]["name"], "Portátil");
    tokio::time::sleep(Duration::from_millis(5)).await;
    let (code, _) = request(
        a_addr,
        TOKEN,
        "DELETE",
        &format!("/api/v1/browsers/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, 204);
    b.group.merge(&a.group.snapshot());
    nido::browser::reconcile(&b);
    let errs = ext.wait_for("error", 1).await;
    assert_eq!(errs[0]["code"], "unauthorized");
    let (_, phones) = request(b_addr, TOKEN, "GET", "/api/v1/phones", None, None).await;
    assert_eq!(phones, json!([]));
}

/// El alcance va en los flujos del túnel del navegador, no en su token: sin token principal
/// (`--no-auth`), sin cabecera o con otro token, por ellos solo se llega a `/api/v1/browser`.
#[tokio::test(flavor = "multi_thread")]
async fn the_browser_scope_does_not_depend_on_the_token() {
    let _limit = nido::watchdog::limit(Duration::from_secs(60));
    let tmp = tempfile::tempdir().unwrap();
    let (st, addr) = nido_with(tmp.path(), None).await;
    let (_dev, token, _id, tunnel, ext) = paired_extension(&st, addr, false).await;
    for (method, path) in [
        ("GET", "/api/v1/sessions"),
        ("GET", "/api/v1/phones"),
        ("GET", "/api/v1/browsers"),
        ("GET", "/api/v1/e2e"),
        ("POST", "/api/v1/mcp/send"),
        ("POST", "/api/v1/browsers/pair"),
        ("POST", "/api/v1/browsers/call"),
    ] {
        for t in [None, Some(token.as_str()), Some(TOKEN)] {
            assert!(
                refused(tunnel.http(method, path, t).await),
                "{method} {path} {t:?}"
            );
        }
    }
    // Su WebSocket, solo con su token.
    assert!(tunnel.browser_ws(TOKEN).await.is_err());
    // Peticiones encadenadas en la misma conexión, y el túnel cortado justo después: ninguna
    // llega a la API (crearía un código de emparejar).
    let mut s = tunnel.flow().await;
    let mut req = String::new();
    for path in [
        "/api/v1/browser",
        "/api/v1/browsers/pair",
        "/api/v1/browsers/pair",
    ] {
        req.push_str(&format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n"
        ));
    }
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut raw))
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&raw[..n]).into_owned();
    assert!(!text.contains(" 200 "), "{text}");
    drop(s);
    let mut s2 = tunnel.flow().await;
    s2.write_all(req.as_bytes()).await.unwrap();
    drop(s2);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!st.pairing().is_open());
    // Y la conexión de antes sigue viva.
    ext.send
        .send(Message::Text(r#"{"type":"ping"}"#.into()))
        .unwrap();
    ext.wait_for("pong", 1).await;
    // Fuera del túnel, sin token, la API sigue abierta (es `--no-auth`): lo cierra el túnel.
    let (code, _) = request(addr, "", "GET", "/api/v1/sessions", None, None).await;
    assert_eq!(code, 200);
}

/// `nido mcp-browser` contra un nido de verdad: lo que verá Claude.
#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_server_drives_the_browser_through_the_api() {
    use nido::mcp_browser::{Guard, LocalApi, State, handle};
    let _limit = nido::watchdog::limit(Duration::from_secs(60));
    let tmp = tempfile::tempdir().unwrap();
    let (st, addr) = nido(tmp.path()).await;
    let (_dev, _token, id, _tunnel, ext) = paired_extension(&st, addr, true).await;
    wait_until(|| st.browsers.tools().is_some()).await;
    let sid = session(&st, "proyecto").await;
    let mcp = Arc::new(State {
        session: Some(sid.clone()),
        api: Arc::new(LocalApi {
            client: Api {
                addr,
                token: Some(TOKEN.into()),
            },
            session: sid.clone(),
        }),
        save_dir: tmp.path().join("capturas"),
        guard: Guard::default(),
        published: Arc::default(),
    });
    let ask = |msg: Value| {
        let mcp = mcp.clone();
        async move {
            tokio::task::spawn_blocking(move || handle(&mcp, &msg))
                .await
                .unwrap()
        }
    };
    let out = ask(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await;
    let names: Vec<&str> = out[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"navigate") && names.contains(&"computer"),
        "{names:?}"
    );
    assert!(names.contains(&"select_browser") && !names.contains(&"focus_window"));

    let call = |id: u64, name: &str, args: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": args}})
    };
    let out = ask(call(
        2,
        "navigate",
        json!({"url": "https://example.invalid"}),
    ))
    .await;
    let r = &out[0]["result"];
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["content"][0]["text"], "fui a \"https://example.invalid\"");
    assert!(
        ext.seen("tool_call")[0]["session"]
            .as_str()
            .unwrap()
            .ends_with(&sid)
    );

    // Un error de nido llega como `isError`, en inglés.
    let out = ask(call(3, "huge", json!({}))).await;
    let r = &out[0]["result"];
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("over 8 MB"),
        "{r}"
    );

    // Las de nido.
    let out = ask(call(4, "list_connected_browsers", json!({}))).await;
    let text = out[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(text.contains(&id) && text.contains("Chrome casa"), "{text}");
    let out = ask(call(5, "switch_browser", json!({"browser": id}))).await;
    assert_eq!(out[0]["result"]["isError"], false, "{}", out[0]);
    assert_eq!(
        st.registry
            .lock()
            .await
            .get(&sid)
            .unwrap()
            .browser
            .as_deref(),
        Some(id.as_str())
    );
    assert!(
        ext.seen("tool_call")
            .iter()
            .any(|c| c["tool"] == "focus_window")
    );
    let out = ask(call(6, "select_browser", json!({"browser": "no-existe"}))).await;
    assert_eq!(out[0]["result"]["isError"], true, "{}", out[0]);

    // Una captura con `save_to_disk`: guardada en el equipo de la sesión.
    let out = ask(call(
        7,
        "computer",
        json!({"action": "screenshot", "save_to_disk": true, "size": 100}),
    ))
    .await;
    let r = &out[0]["result"];
    let text = r["content"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|c| c["text"].as_str())
        .unwrap();
    let path = text.strip_prefix("Saved to ").unwrap();
    assert_eq!(std::fs::read(path).unwrap().len(), 100, "{r}");
}

/// El método que el enlace entre equipos de la prueba hace fallar una vez (502).
static FAIL_NEXT: Mutex<Option<String>> = Mutex::new(None);

fn tool_list(names: &[&str]) -> Value {
    Value::Array(
        names
            .iter()
            .map(|n| json!({"name": n, "description": n, "inputSchema": {"type": "object"}}))
            .collect(),
    )
}

async fn current_tools(addr: SocketAddr) -> Vec<String> {
    let (_, t) = request(addr, TOKEN, "GET", "/api/v1/browsers/tools", None, None).await;
    t["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap().to_owned())
        .collect()
}

async fn tools_become(addr: SocketAddr, want: &[&str]) {
    for _ in 0..200 {
        if current_tools(addr).await == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("la lista es {:?}, no {want:?}", current_tools(addr).await);
}

/// La lista de herramientas va con el navegador que la mandó: una versión inflada no se
/// publica (y el navegador sigue), el dueño la cambia aunque baje de versión, otro solo la quita
/// con una versión mayor, y al quitar al dueño vale la de otro navegador vivo (o ninguna).
#[tokio::test(flavor = "multi_thread")]
async fn the_tool_list_follows_its_browser() {
    let _limit = nido::watchdog::limit(Duration::from_secs(60));
    let tmp = tempfile::tempdir().unwrap();
    let (st, addr) = nido(tmp.path()).await;
    let (_d1, t1, id1, tun1, ext1) = paired_extension(&st, addr, false).await;
    let (_d2, t2, id2, tun2, ext2) = paired_extension(&st, addr, false).await;
    drop((ext1, ext2));

    // Versión inflada: sin lista, pero el navegador funciona.
    let ws = tun1.browser_ws(&t1).await.unwrap();
    let inflated =
        Extension::start_as(ws, "18446744073709551615", Some(tool_list(&["navigate"]))).await;
    let sid = session(&st, "proyecto").await;
    st.registry
        .lock()
        .await
        .update(&sid, |s| s.browser = Some(id1.clone()))
        .unwrap();
    let (code, _) = call(
        addr,
        &sid,
        "navigate",
        json!({"url": "https://a.invalid"}),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert!(current_tools(addr).await.is_empty());
    assert!(st.group.browser_tools().is_none());
    drop(inflated);

    // El 1 con 0.2.0; el 2 con la misma versión no la quita; con una mayor, sí.
    let ws = tun1.browser_ws(&t1).await.unwrap();
    let e1 = Extension::start_as(ws, "0.2.0", Some(tool_list(&["uno"]))).await;
    tools_become(addr, &["uno"]).await;
    let ws = tun2.browser_ws(&t2).await.unwrap();
    let e2 = Extension::start_as(ws, "0.2.0", Some(tool_list(&["dos"]))).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(current_tools(addr).await, ["uno"]);
    drop(e2);
    let ws = tun2.browser_ws(&t2).await.unwrap();
    let e2 = Extension::start_as(ws, "0.3.0", Some(tool_list(&["dos", "tres"]))).await;
    tools_become(addr, &["dos", "tres"]).await;
    // El dueño baja de versión: vale la suya nueva (el 1 tiene 0.2.0, menor que la de antes,
    // pero mayor que la nueva del 2).
    drop(e2);
    let ws = tun2.browser_ws(&t2).await.unwrap();
    let e2 = Extension::start_as(ws, "0.1.0", Some(tool_list(&["dos"]))).await;
    tools_become(addr, &["uno"]).await;
    drop(e1);

    // Quitado el dueño, vale la del otro; quitados los dos, ninguna.
    let (code, _) = request(
        addr,
        TOKEN,
        "DELETE",
        &format!("/api/v1/browsers/{id1}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, 204);
    tools_become(addr, &["dos"]).await;
    let (code, _) = request(
        addr,
        TOKEN,
        "DELETE",
        &format!("/api/v1/browsers/{id2}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, 204);
    tools_become(addr, &[]).await;
    assert!(st.group.browser_tools().is_none());
    drop(e2);
}

/// Un navegador de otro equipo, con este nido sin hub: el error, al momento.
#[tokio::test(flavor = "multi_thread")]
async fn a_browser_out_of_reach_fails_at_once() {
    let _limit = nido::watchdog::limit(Duration::from_secs(30));
    let tmp = tempfile::tempdir().unwrap();
    let (st, addr) = nido(tmp.path()).await;
    let key = B64.encode([7u8; 32]);
    st.group.add_member("b-id", &key, "equipo-b");
    st.group.merge(&nido::group::State {
        browsers: vec![nido::group::BrowserEntry {
            id: "lejos".into(),
            machine: key,
            name: "Chrome lejos".into(),
            at: 1,
            removed: false,
        }],
        ..Default::default()
    });
    let sid = session(&st, "proyecto").await;
    st.registry
        .lock()
        .await
        .update(&sid, |s| s.browser = Some("lejos".into()))
        .unwrap();
    let started = std::time::Instant::now();
    let (code, r) = call(addr, &sid, "navigate", json!({}), None).await;
    assert_eq!(code, 409, "{r}");
    assert!(r["error"].as_str().unwrap().contains("hub"), "{r}");
    assert!(started.elapsed() < Duration::from_secs(2));
}
