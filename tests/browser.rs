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

/// La parte de secretos de la extensión de mentira: su clave privada, lo que abrió y si la
/// próxima escritura contesta `secret_key_stale`.
struct Keyed {
    private: [u8; 32],
    browser_id: Mutex<String>,
    opened: Mutex<Vec<Value>>,
    /// Cuántas escrituras más contestan `secret_key_stale`.
    stale: std::sync::atomic::AtomicUsize,
}

impl Keyed {
    fn new(seed: u8) -> Arc<Self> {
        Arc::new(Self {
            private: [seed; 32],
            browser_id: Mutex::new(String::new()),
            opened: Mutex::new(Vec::new()),
            stale: Default::default(),
        })
    }

    fn public(&self) -> [u8; 32] {
        *x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(self.private)).as_bytes()
    }

    fn hello_key(&self) -> Value {
        use sha2::Digest;
        let public = self.public();
        json!({"alg": "x25519-hkdf-sha256-aes256gcm", "pub": B64URL.encode(public),
            "kid": B64URL.encode(&sha2::Sha256::digest(public)[..8])})
    }

    /// Abre el sobre de un `tool_call` como haría la extensión (con WebCrypto).
    fn open(&self, sealed: &Value, call_id: u64) -> Option<Value> {
        use aes_gcm::aead::{Aead, KeyInit, Payload};
        let me = x25519_dalek::StaticSecret::from(self.private);
        let epk: [u8; 32] = B64URL
            .decode(sealed["epk"].as_str()?)
            .ok()?
            .try_into()
            .ok()?;
        let shared = me.diffie_hellman(&x25519_dalek::PublicKey::from(epk));
        let mut salt = epk.to_vec();
        salt.extend_from_slice(&self.public());
        let mut key = [0u8; 32];
        hkdf::Hkdf::<sha2::Sha256>::new(Some(&salt), shared.as_bytes())
            .expand(b"nido-secret-v1", &mut key)
            .ok()?;
        let aad = format!(
            "nido-secret-v1|{}|{call_id}",
            self.browser_id.lock().unwrap()
        );
        let nonce = B64URL.decode(sealed["nonce"].as_str()?).ok()?;
        let ct = B64URL.decode(sealed["ct"].as_str()?).ok()?;
        let plain = aes_gcm::Aes256Gcm::new((&key).into())
            .decrypt(
                aes_gcm::Nonce::from_slice(&nonce),
                Payload {
                    msg: &ct,
                    aad: aad.as_bytes(),
                },
            )
            .ok()?;
        serde_json::from_slice(&plain).ok()
    }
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
    async fn start_as(ws: Ws, version: &str, tools: Option<Value>) -> Self {
        Self::start_full(ws, version, tools, None).await
    }

    /// Con una clave para los secretos en el `hello`.
    async fn start_keyed(ws: Ws, keyed: Arc<Keyed>) -> Self {
        let list = serde_json::from_str(TOOLS).unwrap();
        Self::start_full(ws, "0.2.0", Some(list), Some(keyed)).await
    }

    async fn start_full(
        mut ws: Ws,
        version: &str,
        tools: Option<Value>,
        keyed: Option<Arc<Keyed>>,
    ) -> Self {
        let mut hello = json!({"type": "hello", "browser_id": "id-de-la-extension",
            "name": "Chrome", "os": "linux", "ua": "prueba", "version": version});
        if let Some(k) = &keyed {
            hello["secret_key"] = k.hello_key();
        }
        ws.send(Message::Text(hello.to_string().into()))
            .await
            .unwrap();
        let welcome = match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str::<Value>(&t).unwrap(),
            other => panic!("sin welcome: {other:?}"),
        };
        if let Some(k) = &keyed {
            *k.browser_id.lock().unwrap() = welcome["browser_id"].as_str().unwrap().to_owned();
        }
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
            let keyed = keyed.clone();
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
                        tokio::spawn(answer(v, send, keyed.clone()));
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
async fn answer(call: Value, send: mpsc::UnboundedSender<Message>, keyed: Option<Arc<Keyed>>) {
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
        // El campo: «pw», de contraseña; «user», de usuario; «plain», de nada; «framed», de
        // contraseña dentro de otra página; «leaky» y «tainted», de contraseña, pero
        // `fill_secret` falla (con el valor en el texto o con un código).
        "secret_target" => {
            let kind = match input["ref"].as_str() {
                Some("pw" | "framed" | "leaky" | "tainted") => json!("password"),
                Some("user") => json!("username"),
                Some("plain") => Value::Null,
                _ => {
                    let _ = send.send(reply(text("no such field".into()), true));
                    return;
                }
            };
            let (top_origin, top_url) = match input["ref"].as_str() {
                Some("framed") => ("https://www.example.com", "https://www.example.com/"),
                _ => (
                    "https://login.example.com",
                    "https://login.example.com/session",
                ),
            };
            let target = json!({"origin": "https://login.example.com",
                "url": "https://login.example.com/session", "top_origin": top_origin,
                "top_url": top_url, "title": "Entrar",
                "field": {"tag": "input", "type": "password", "name": "p", "id": "p",
                    "autocomplete": "current-password", "label": "Clave", "kind": kind}});
            reply(text(target.to_string()), false)
        }
        "fill_secret" => {
            let Some(k) = keyed else {
                let _ = send.send(reply(text("no keys".into()), true));
                return;
            };
            let stale = k
                .stale
                .fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |n| n.checked_sub(1),
                )
                .is_ok();
            // Sellado para otra clave: como la extensión de verdad, `secret_key_stale`.
            let own_kid = k.hello_key()["kid"].clone();
            if stale || input["sealed"]["kid"] != own_kid {
                let _ = send.send(reply(
                    text("secret_key_stale: the key changed".into()),
                    true,
                ));
                return;
            }
            match k.open(&input["sealed"], id.as_u64().unwrap()) {
                Some(plain) if input["ref"] == "leaky" => {
                    let value = plain["value"].as_str().unwrap().to_owned();
                    k.opened.lock().unwrap().push(plain);
                    reply(text(format!("could not type {value}")), true)
                }
                Some(_) if input["ref"] == "tainted" => {
                    reply(text(format!("tab_tainted: tab {}", input["tabId"])), true)
                }
                Some(plain) => {
                    k.opened.lock().unwrap().push(plain);
                    reply(text("typed".into()), false)
                }
                None => reply(text("bad_envelope".into()), true),
            }
        }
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
    paired_with(st, addr, tools, None).await
}

/// Lo mismo, con una clave para los secretos (y la lista de siempre).
async fn paired_with(
    st: &Arc<AppState>,
    addr: SocketAddr,
    tools: bool,
    keyed: Option<Arc<Keyed>>,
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
    let ext = match keyed {
        Some(k) => Extension::start_keyed(ws, k).await,
        None => Extension::start(ws, tools).await,
    };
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

// ---------- Secretos para el navegador ----------

const VALUE: &str = "correct horse battery staple";
const ORIGIN: &str = "https://login.example.com";

/// Un teléfono emparejado (el que contesta las preguntas): su token.
/// Un teléfono emparejado hace dos horas (uno recién emparejado no puede aprobar); su token.
fn phone(st: &AppState) -> String {
    device(st, [9u8; 32], "tel", 2 * 3600)
}

/// Un dispositivo emparejado hace `age` segundos; su token.
fn device(st: &AppState, key: [u8; 32], name: &str, age: u64) -> String {
    st.group.add_device(&key, name);
    let mut phones = st.phones.lock().unwrap();
    let p = phones.add(&key, name, None).unwrap();
    // Se emparejó antes: se cambia en el disco y se vuelve a leer, como al arrancar.
    let path = st.paths.data.join("phones.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for d in saved.as_array_mut().unwrap() {
        if d["id"] == p.id.as_str() {
            d["added"] = (d["added"].as_u64().unwrap() - age).into();
        }
    }
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    *phones = nido::e2e::Phones::load(path);
    p.token
}

/// Dónde se aprueba un secreto para el navegador `id` de `st`: el campo de contraseña de
/// `ORIGIN`, en su página.
fn spot(st: &AppState, id: &str) -> nido::browser_secrets::Spot {
    let (_, identity) = nido::browser_secrets::pairing(st, id).unwrap();
    nido::browser_secrets::Spot {
        browser: id.to_owned(),
        machine: st.group.own_key.clone(),
        identity,
        origin: ORIGIN.to_owned(),
        top_origin: ORIGIN.to_owned(),
        kind: nido::browser_secrets::Kind::Password,
    }
}

/// Una sesión «en marcha»: un socket de guardián que acepta conexiones (es lo que mira
/// `launch::is_alive`). La pregunta de una sesión que no vive se cierra.
async fn live_session(st: &AppState, name: &str) -> (String, std::os::unix::net::UnixListener) {
    let id = session(st, name).await;
    let sock = st.paths.socket(&id);
    std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
    let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    assert!(nido::launch::is_alive(&st.paths, &id));
    (id, l)
}

/// La pregunta que espera la sesión, cuando llegue.
async fn asked(st: &AppState, sid: &str) -> nido::browser_secrets::AskView {
    for _ in 0..400 {
        if let Some(v) = st.browser_asks.view_for(sid) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no llega la pregunta");
}

fn fill_in(
    addr: SocketAddr,
    sid: &str,
    field: &str,
    secret: &str,
) -> tokio::task::JoinHandle<(u16, Value)> {
    let input = json!({"tabId": 1, "ref": field, "secret": secret});
    let sid = sid.to_owned();
    tokio::spawn(async move { call(addr, &sid, "fill_secret", input, None).await })
}

async fn answer_ask(addr: SocketAddr, token: &str, sid: &str, body: Value) -> (u16, Value) {
    let path = format!("/api/v1/sessions/{sid}/browser-secret");
    request(addr, token, "POST", &path, None, Some(body)).await
}

fn fills(ext: &Extension) -> Vec<Value> {
    ext.seen("tool_call")
        .into_iter()
        .filter(|c| c["tool"] == "fill_secret")
        .collect()
}

fn opened(k: &Keyed) -> Vec<Value> {
    k.opened.lock().unwrap().clone()
}

fn plain(name: &str, kind: &str) -> Value {
    json!({"v": 1, "name": name, "value": VALUE, "origins": [ORIGIN], "fields": [kind]})
}

/// El camino entero en un equipo: pide valor y aprobación, sella, la extensión abre el sobre; la
/// segunda vez, sin preguntar; otro tipo de campo, solo la aprobación. La sesión nunca ve el valor.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_is_typed_without_the_session_seeing_it() {
    let _limit = nido::watchdog::limit(Duration::from_secs(120));
    let tmp = tempfile::tempdir().unwrap();
    let (st, addr) = nido(tmp.path()).await;
    let keyed = Keyed::new(7);
    let (_dev, btoken, id, _tunnel, ext) = paired_with(&st, addr, true, Some(keyed.clone())).await;
    let tel = phone(&st);
    let (sid, _holder) = live_session(&st, "deploy").await;

    // Lo interno de los secretos no se llama desde una sesión.
    let (code, r) = call(
        addr,
        &sid,
        "secret_target",
        json!({"tabId": 1, "ref": "pw"}),
        None,
    )
    .await;
    assert_eq!(code, 400, "{r}");
    let batch = json!({"actions": [{"tool": "navigate"}, {"tool": "fill_secret"}]});
    let (code, r) = call(addr, &sid, "browser_batch", batch, None).await;
    assert_eq!(code, 400, "{r}");
    assert!(ext.seen("tool_call").is_empty());

    let pending = fill_in(addr, &sid, "pw", "example-login");
    let ask = asked(&st, &sid).await;
    let view = serde_json::to_value(&ask).unwrap();
    assert_eq!(view["new"], true, "{view}");
    assert_eq!(view["name"], "example-login");
    assert_eq!(view["origin"], ORIGIN);
    assert_eq!(view["url"], "https://login.example.com/session");
    assert!(view.get("top_url").is_none(), "{view}");
    assert_eq!(view["title"], "Entrar");
    assert_eq!(view["field"], json!({"kind": "password", "label": "Clave"}));
    assert_eq!(view["browser"]["id"], id.as_str());
    assert_eq!(view["first"], true, "nunca ha recibido un secreto: {view}");
    // Recién emparejado: lo dice la vista (el diálogo lo destaca) y salió el aviso.
    let paired = view["browser"]["paired_at"].as_u64().unwrap();
    let now = nido::registry::now_ms();
    assert!(paired <= now && now - paired < 60_000, "{view}");
    let pushed = st.paired_pushes.lock().unwrap().clone();
    assert_eq!(pushed.len(), 1, "{pushed:?}");
    assert!(
        pushed[0].starts_with("Navegador emparejado: Chrome casa en "),
        "{pushed:?}"
    );
    assert_eq!(view["session"]["name"], "deploy");
    assert_eq!(view["session"]["id"], sid.as_str());
    // También en la lista de sesiones.
    let (_, sessions) = request(addr, TOKEN, "GET", "/api/v1/sessions", None, None).await;
    assert!(sessions.to_string().contains(&ask.id), "{sessions}");

    // Ni el token principal (el de las sesiones) ni el del navegador contestan.
    let yes = json!({"ask": ask.id, "approve": true, "value": VALUE});
    for t in [TOKEN, btoken.as_str()] {
        let (code, r) = answer_ask(addr, t, &sid, yes.clone()).await;
        assert!(refused(code), "{code} {r}");
    }
    // Un dispositivo recién emparejado (pudo emparejarlo una sesión) no aprueba.
    let fresh = device(&st, [8u8; 32], "nuevo", 0);
    let (code, r) = answer_ask(addr, &fresh, &sid, yes.clone()).await;
    assert_eq!(code, 403, "{r}");
    let e = r["error"].as_str().unwrap();
    assert!(
        e.contains("too new") || e.contains("demasiado nuevo"),
        "{r}"
    );
    // Es nuevo: hace falta el valor.
    let (code, r) = answer_ask(addr, &tel, &sid, json!({"ask": ask.id, "approve": true})).await;
    assert_eq!(code, 400, "{r}");
    let (code, r) = answer_ask(addr, &tel, &sid, yes.clone()).await;
    assert_eq!(code, 200, "{r}");
    let (code, r) = answer_ask(addr, &tel, &sid, yes.clone()).await;
    assert_eq!(code, 404, "la primera vale: {r}");

    let (code, r) = pending.await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["is_error"], false, "{r}");
    assert!(r.to_string().contains("Wrote secret"), "{r}");
    assert!(!r.to_string().contains(VALUE));
    let f = fills(&ext);
    assert_eq!(f.len(), 1);
    let cid = f[0]["id"].as_u64().unwrap();
    assert!(nido::browser_secrets::SEALED_IDS.contains(&cid), "{cid}");
    assert!(!f[0].to_string().contains(VALUE));
    assert_eq!(f[0]["input"]["secret"], "example-login");
    assert_eq!(opened(&keyed), vec![plain("example-login", "password")]);

    // La segunda vez, sin preguntar.
    let (code, r) = fill_in(addr, &sid, "pw", "example-login").await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["is_error"], false, "{r}");
    assert_eq!(opened(&keyed).len(), 2);
    assert_ne!(fills(&ext)[1]["id"], f[0]["id"]);

    // Ni la lista ni el disco de la API enseñan el valor.
    let (_, list) = request(addr, TOKEN, "GET", "/api/v1/browser-secrets", None, None).await;
    assert!(!list.to_string().contains(VALUE), "{list}");
    assert_eq!(list["secrets"][0]["name"], "example-login");
    assert_eq!(list["secrets"][0]["approvals"][0]["origin"], ORIGIN);
    assert_eq!(list["secrets"][0]["approvals"][0]["browser"], id.as_str());
    // La aprobación va ligada al equipo, a la identidad del navegador y a la página.
    let a = &list["secrets"][0]["approvals"][0];
    let want = spot(&st, &id);
    assert_eq!(a["machine"], want.machine.as_str(), "{a}");
    assert_eq!(a["identity"], want.identity.as_str(), "{a}");
    assert_eq!(a["top_origin"], ORIGIN, "{a}");

    // Un campo de usuario del mismo secreto: solo la aprobación.
    let pending = fill_in(addr, &sid, "user", "example-login");
    let ask = asked(&st, &sid).await;
    assert!(!ask.new);
    assert!(!ask.first, "ya recibió uno");
    let (code, r) = answer_ask(
        addr,
        &tel,
        &sid,
        json!({"ask": ask.id, "approve": true, "value": "x"}),
    )
    .await;
    assert_eq!(code, 400, "sobra el valor: {r}");
    let (code, r) = answer_ask(addr, &tel, &sid, json!({"ask": ask.id, "approve": true})).await;
    assert_eq!(code, 200, "{r}");
    let (code, r) = pending.await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(opened(&keyed)[2], plain("example-login", "username"));

    // El mismo campo dentro de otra página: se pregunta otra vez (solo la aprobación).
    let pending = fill_in(addr, &sid, "framed", "example-login");
    let ask = asked(&st, &sid).await;
    assert!(!ask.new);
    assert_eq!(ask.top_url.as_deref(), Some("https://www.example.com/"));
    let (code, r) = answer_ask(addr, &tel, &sid, json!({"ask": ask.id, "reject": true})).await;
    assert_eq!(code, 200, "{r}");
    let (code, r) = pending.await.unwrap();
    assert_ne!(code, 200, "{r}");
    assert_eq!(opened(&keyed).len(), 3);

    // Lo que dice la extensión al fallar no llega a la sesión: solo un código conocido.
    let (code, r) = fill_in(addr, &sid, "leaky", "example-login").await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["is_error"], true, "{r}");
    assert!(!r.to_string().contains(VALUE), "{r}");
    assert!(
        r.to_string().contains("the browser reported an error"),
        "{r}"
    );
    let (code, r) = fill_in(addr, &sid, "tainted", "example-login")
        .await
        .unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["is_error"], true, "{r}");
    assert!(
        r.to_string()
            .contains("the browser did not write the secret (tab_tainted)"),
        "{r}"
    );
    assert!(!r.to_string().contains("tab 1"), "sin el detalle: {r}");

    // Un valor para un secreto que ya existe (lo crearon mientras): 409, sin pisar el de antes.
    let pending = fill_in(addr, &sid, "pw", "otro-login");
    let ask = asked(&st, &sid).await;
    assert!(ask.new);
    st.browser_secrets
        .create("otro-login", "el-de-antes", &spot(&st, &id), 1)
        .unwrap();
    let body = json!({"ask": ask.id, "approve": true, "value": VALUE});
    let (code, r) = answer_ask(addr, &tel, &sid, body).await;
    assert_eq!(code, 409, "{r}");
    let (code, r) = pending.await.unwrap();
    assert_ne!(code, 200, "{r}");
    assert!(!r.to_string().contains(VALUE), "{r}");
    let (code, _) = request(
        addr,
        TOKEN,
        "DELETE",
        "/api/v1/browser-secrets/otro-login",
        None,
        None,
    )
    .await;
    assert_eq!(code, 200);

    // Olvidar el origen y borrar.
    let path = "/api/v1/browser-secrets/example-login?origin=https%3A%2F%2Flogin.example.com";
    let (code, r) = request(addr, TOKEN, "DELETE", path, None, None).await;
    assert_eq!(code, 200, "{r}");
    let (_, list) = request(addr, TOKEN, "GET", "/api/v1/browser-secrets", None, None).await;
    assert_eq!(list["secrets"][0]["approvals"], json!([]), "{list}");
    let (code, _) = request(
        addr,
        TOKEN,
        "DELETE",
        "/api/v1/browser-secrets/example-login",
        None,
        None,
    )
    .await;
    assert_eq!(code, 200);
    let (_, list) = request(addr, TOKEN, "GET", "/api/v1/browser-secrets", None, None).await;
    assert_eq!(list["secrets"], json!([]));
}

/// Un campo que no es de secretos, sin preguntar; un secreto que el usuario rechaza; y una
/// extensión sin clave, sin preguntar.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_is_refused_without_asking_or_by_the_user() {
    let _limit = nido::watchdog::limit(Duration::from_secs(120));
    let tmp = tempfile::tempdir().unwrap();
    let (st, addr) = nido(&tmp.path().join("a")).await;
    let keyed = Keyed::new(8);
    let (_dev, _t, _id, _tunnel, ext) = paired_with(&st, addr, true, Some(keyed.clone())).await;
    let tel = phone(&st);
    let (sid, _holder) = live_session(&st, "deploy").await;

    // kind null: error al momento, sin pregunta.
    let (code, r) = fill_in(addr, &sid, "plain", "example-login").await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["is_error"], true, "{r}");
    assert!(r.to_string().contains("one-time-code"), "{r}");
    assert!(st.browser_asks.view_for(&sid).is_none());
    // El error de la extensión, tal cual.
    let (code, r) = fill_in(addr, &sid, "nada", "example-login").await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert!(r.to_string().contains("no such field"), "{r}");
    // Un nombre que no vale, sin llegar al navegador.
    let n = ext.seen("tool_call").len();
    let (code, r) = fill_in(addr, &sid, "pw", "Con Espacio").await.unwrap();
    assert_eq!(code, 400, "{r}");
    assert_eq!(ext.seen("tool_call").len(), n);

    // El usuario rechaza.
    let pending = fill_in(addr, &sid, "pw", "otro");
    let ask = asked(&st, &sid).await;
    // Otra sesión que pide el mismo secreto mientras: ya espera al usuario.
    let (sid2, _holder2) = live_session(&st, "otra").await;
    let (code, r) = fill_in(addr, &sid2, "pw", "otro").await.unwrap();
    assert_eq!(code, 409, "{r}");
    let (code, r) = answer_ask(addr, &tel, &sid, json!({"ask": ask.id, "reject": true})).await;
    assert_eq!(code, 200, "{r}");
    let (code, r) = pending.await.unwrap();
    assert_eq!(code, 403, "{r}");
    assert!(
        r["error"].as_str().unwrap().contains("did not approve"),
        "{r}"
    );
    assert!(fills(&ext).is_empty());
    assert!(st.browser_secrets.list().is_empty());

    // Una extensión sin clave: no admite secretos, y no se pregunta.
    let (st2, addr2) = nido(&tmp.path().join("b")).await;
    let (_d2, _t2, _i2, _tn2, ext2) = paired_extension(&st2, addr2, true).await;
    phone(&st2);
    let sid = session(&st2, "deploy").await;
    let (code, r) = fill_in(addr2, &sid, "pw", "example-login").await.unwrap();
    assert_eq!(code, 409, "{r}");
    assert!(r["error"].as_str().unwrap().contains("nido-chrome"), "{r}");
    assert!(ext2.seen("tool_call").is_empty());
}

/// La extensión dice `secret_key_stale`: nido vuelve a sellar (otro id) y reintenta una vez.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_key_is_sealed_again_once() {
    let _limit = nido::watchdog::limit(Duration::from_secs(120));
    let tmp = tempfile::tempdir().unwrap();
    let (st, addr) = nido(tmp.path()).await;
    let keyed = Keyed::new(9);
    let (_dev, _t, id, _tunnel, ext) = paired_with(&st, addr, true, Some(keyed.clone())).await;
    st.browser_secrets
        .create("example-login", VALUE, &spot(&st, &id), 1)
        .unwrap();
    let sid = session(&st, "deploy").await;
    keyed.stale.store(1, std::sync::atomic::Ordering::SeqCst);
    let (code, r) = fill_in(addr, &sid, "pw", "example-login").await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["is_error"], false, "{r}");
    let f = fills(&ext);
    assert_eq!(f.len(), 2);
    assert_ne!(f[0]["id"], f[1]["id"]);
    assert_ne!(
        f[0]["input"]["sealed"]["epk"],
        f[1]["input"]["sealed"]["epk"]
    );
    assert_eq!(opened(&keyed), vec![plain("example-login", "password")]);
    // Si sigue sin valer, el error, sin un tercer intento.
    keyed.stale.store(2, std::sync::atomic::Ordering::SeqCst);
    let (code, r) = fill_in(addr, &sid, "pw", "example-login").await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["is_error"], true, "{r}");
    assert!(r.to_string().contains("secret_key_stale"), "{r}");
    assert_eq!(fills(&ext).len(), 4);
    assert_eq!(opened(&keyed).len(), 1);
}

/// La sesión en A y el navegador en B: A pregunta y sella con la clave que le da B; B solo pasa
/// el sobre (con el id que eligió A), nunca ve el valor y no guarda nada. Y la extensión cambia
/// de clave entre medias: el primer sobre da `secret_key_stale` y el segundo vale.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_goes_sealed_to_a_browser_on_another_machine() {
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
    // Todo lo que pasa entre los equipos (ida y vuelta), y la clave de otra conexión en las dos
    // primeras `browser_secret_key`: la extensión «cambió de clave» entre medias.
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let traffic = Arc::new(Mutex::new(Vec::<String>::new()));
    let fake_keys = Arc::new(std::sync::atomic::AtomicUsize::new(2));
    let other_key = Keyed::new(99).hello_key();
    let link = |to: Arc<AppState>, from: Member| -> server::PeerLink {
        let (methods, traffic) = (methods.clone(), traffic.clone());
        let (fake_keys, other_key) = (fake_keys.clone(), other_key.clone());
        Box::new(move |_m: Member, method: String, params: Value| {
            let (to, from) = (to.clone(), from.clone());
            let (methods, traffic) = (methods.clone(), traffic.clone());
            let (fake_keys, other_key) = (fake_keys.clone(), other_key.clone());
            Box::pin(async move {
                methods.lock().unwrap().push(method.clone());
                traffic.lock().unwrap().push(params.to_string());
                let params = serde_json::from_str(&params.to_string()).unwrap();
                let mut r = nido::mcp_api::peer_call(&to, &from, &method, params).await;
                let swap = method == "browser_secret_key"
                    && fake_keys
                        .fetch_update(
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                            |n| n.checked_sub(1),
                        )
                        .is_ok();
                if swap {
                    let mut k = other_key.clone();
                    k["paired_at"] = r.as_ref().unwrap()["paired_at"].clone();
                    k["identity"] = r.as_ref().unwrap()["identity"].clone();
                    r = Ok(k);
                }
                traffic.lock().unwrap().push(format!("{r:?}"));
                r
            })
        })
    };
    assert!(a.set_peer_link(link(b.clone(), ma.clone())));
    assert!(b.set_peer_link(link(a.clone(), mb.clone())));

    let keyed = Keyed::new(10);
    let (_dev, _t, id, _tunnel, ext) = paired_with(&b, b_addr, true, Some(keyed.clone())).await;
    wait_until(|| b.group.browser_tools().is_some()).await;
    a.group.merge(&b.group.snapshot());
    let tel = phone(&a);
    let (sid, _holder) = live_session(&a, "deploy").await;

    let pending = fill_in(a_addr, &sid, "pw", "example-login");
    let ask = asked(&a, &sid).await;
    assert_eq!(ask.browser.id, id);
    assert_eq!(ask.browser.machine, "equipo-b");
    assert!(ask.browser.paired_at > 0);
    let (code, r) = answer_ask(
        a_addr,
        &tel,
        &sid,
        json!({"ask": ask.id, "approve": true, "value": VALUE}),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    let (code, r) = pending.await.unwrap();
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["is_error"], false, "{r}");
    assert_eq!(opened(&keyed), vec![plain("example-login", "password")]);
    let f = fills(&ext);
    assert_eq!(f.len(), 2);
    assert_eq!(f[0]["input"]["sealed"]["kid"], other_key["kid"]);
    assert_eq!(f[1]["input"]["sealed"]["kid"], keyed.hello_key()["kid"]);
    assert_ne!(f[0]["id"], f[1]["id"]);
    for c in &f {
        assert!(nido::browser_secrets::SEALED_IDS.contains(&c["id"].as_u64().unwrap()));
        assert!(c["session"].as_str().unwrap().starts_with("a-id/"), "{c}");
    }
    let keys = methods
        .lock()
        .unwrap()
        .iter()
        .filter(|m| *m == "browser_secret_key")
        .count();
    assert_eq!(keys, 3, "la comprobación, el primer sobre y el segundo");
    // B nunca vio el valor: ni por el enlace entre equipos ni en lo que mandó a la extensión.
    let all = traffic.lock().unwrap().join("\n");
    assert!(all.contains("fill_secret"), "{all}");
    assert!(!all.contains(VALUE));
    assert!(
        !ext.seen
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.to_string().contains(VALUE))
    );
    // El secreto vive en A; B no guarda nada.
    assert_eq!(a.browser_secrets.list().len(), 1);
    assert!(b.browser_secrets.list().is_empty());
    // La aprobación, ligada al equipo B y a la identidad que dio B (la de su clave estática).
    let approval = &a.browser_secrets.list()[0].approvals[0];
    assert_eq!(approval.machine, b.group.own_key);
    assert_eq!(
        approval.identity,
        nido::browser_secrets::pairing(&b, &id).unwrap().1
    );
}

/// Nadie contesta a tiempo: error, la pregunta desaparece, una respuesta tardía da 404 y no se
/// guarda ni se escribe nada.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_nobody_answers_in_time() {
    let _limit = nido::watchdog::limit(Duration::from_secs(120));
    let tmp = tempfile::tempdir().unwrap();
    let (st, addr) = nido(tmp.path()).await;
    let keyed = Keyed::new(11);
    let (_dev, _t, _id, _tunnel, ext) = paired_with(&st, addr, true, Some(keyed.clone())).await;
    let tel = phone(&st);
    let (sid, _holder) = live_session(&st, "deploy").await;
    st.browser_asks.set_wait(Duration::from_millis(500));
    let pending = fill_in(addr, &sid, "pw", "example-login");
    let ask = asked(&st, &sid).await;
    let (code, r) = pending.await.unwrap();
    assert_eq!(code, 408, "{r}");
    assert!(
        r["error"].as_str().unwrap().contains("no answer within"),
        "{r}"
    );
    assert!(st.browser_asks.view_for(&sid).is_none());
    let late = json!({"ask": ask.id, "approve": true, "value": VALUE});
    let (code, r) = answer_ask(addr, &tel, &sid, late).await;
    assert_eq!(code, 404, "{r}");
    assert!(st.browser_secrets.list().is_empty());
    assert!(fills(&ext).is_empty());
}
