//! Navegadores: la extensión de Chrome `nido-chrome`, manejada desde las sesiones de Claude del
//! grupo (ver `docs/plans/2026-12-10-navegador-design.md`).
//!
//! - La extensión se empareja como la web de nido (`nido browser pair`, alcance
//!   `e2e::Scope::Browser`) y llega por el canal cifrado (el hub o `/api/v1/e2e`) y su túnel al
//!   WebSocket `/api/v1/browser` (`ws`), con el token de su emparejamiento. Ese token no vale para
//!   nada más (`auth::guard`).
//! - Por el WebSocket va el protocolo del diseño: `hello`/`welcome`, `tool_list`, `tool_call` y
//!   `tool_result` con ids, `cancel`, `session_closed`, `ping`/`pong`.
//! - Un navegador está en el nido con el que se emparejó. Los demás equipos del grupo lo ven por
//!   la sincronización (`group::BrowserEntry`) y lo usan por `MODE_PEER`, en trabajos con trozos
//!   (`peer_call`): un mensaje cabe en 64 KB y el hub espera 30 s como mucho.
//! - Las sesiones lo usan con `nido mcp-browser` (ver `mcp_browser.rs`), que llama a la API local
//!   (`/api/v1/browsers/…`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::e2e::{self, Host, Scope};
use crate::group::{Member, ToolsStamp};
use crate::mcp_api::{Fail, Machine, fail};
use crate::server::{AppState, error};

/// La ruta del WebSocket de la extensión: la única a la que llega su token.
pub const WS_PATH: &str = "/api/v1/browser";
/// Lo más grande que se acepta de un `tool_result` (base64 incluido).
pub const MAX_RESULT: usize = 8 * 1024 * 1024;
/// Lo más grande que puede llevar `file_upload` (los ficheros, antes del base64), y la entrada de
/// una llamada entre equipos.
pub const MAX_UPLOAD: usize = 10 * 1024 * 1024;
/// Lo más grande de la entrada de una llamada, ya en JSON (los 10 MB en base64 y algo más).
pub const MAX_INPUT: usize = MAX_UPLOAD / 3 * 4 + 64 * 1024;
/// Lo que acepta el WebSocket: más que `MAX_RESULT`, para poder contestar a la sesión que no
/// cabe en vez de cortar la conexión.
const WS_LIMIT: usize = 3 * MAX_RESULT;
/// El cuerpo de `POST /api/v1/browsers/call` (con la entrada de `file_upload` en base64).
pub const CALL_BODY: usize = MAX_INPUT + 64 * 1024;
/// Entre equipos: lo que va dentro de la respuesta (si no, a trozos) y lo que va en cada trozo
/// (antes del base64: unos 48 KB después). Las dos caben en `e2e::PEER_ROOM` con su envoltorio.
pub const INLINE_MAX: usize = 60_000;
pub const CHUNK: usize = 36 * 1024;
/// Lo que se espera la respuesta de otro equipo a `browser_call` y `browser_wait`: más de lo que
/// las retiene él (`Timings::peer_hold`, 20 s) y menos de lo que espera el hub (30 s).
pub const PEER_WAIT: Duration = Duration::from_secs(28);

pub const NO_BROWSERS: &str = "No hay ningún navegador emparejado: instala la extensión \
                               nido-chrome y ejecuta `nido browser pair`";
const TOO_BIG: &str = "el resultado del navegador pasa de 8 MB (las capturas, mejor en JPEG)";
const LOST: &str = "se cortó la conexión con el navegador";
const TIMED_OUT: &str = "el navegador no contestó a tiempo";
const CANCELLED: &str = "llamada cancelada";
const NO_JOB: &str = "no hay ese trabajo";

/// Los plazos (en las pruebas, más cortos).
#[derive(Debug, Clone, Copy)]
pub struct Timings {
    /// Sin nada de la extensión en este tiempo, la conexión está muerta.
    pub idle: Duration,
    /// El plazo de un `tool_call`.
    pub call: Duration,
    /// El de los largos (`gif_creator`, `browser_batch`, `computer` con `wait`).
    pub long_call: Duration,
    /// Lo que retiene `browser_call`/`browser_wait` a otro equipo antes de decir «sigue».
    pub peer_hold: Duration,
    /// Lo que se guarda un resultado ya acabado para otro equipo tras su última lectura.
    pub job_keep: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(60),
            call: Duration::from_secs(60),
            long_call: Duration::from_secs(300),
            peer_hold: Duration::from_secs(20),
            job_keep: Duration::from_secs(120),
        }
    }
}

/// El plazo de una llamada a `tool`.
pub fn deadline(t: &Timings, tool: &str, input: &Value) -> Duration {
    match tool {
        "gif_creator" | "browser_batch" => t.long_call,
        "computer" if input.get("action").and_then(Value::as_str) == Some("wait") => t.long_call,
        _ => t.call,
    }
}

/// Lo que contesta una llamada: el `tool_result` de la extensión (`{content, is_error}`), o por
/// qué no lo hay.
pub type CallResult = Result<Value, Fail>;

/// Lo que se manda a la tarea de una conexión.
enum Out {
    Text(String),
    /// Quitado mientras estaba conectado: `unauthorized` y fuera.
    Kick,
    /// Llegó otra conexión del mismo navegador: fuera sin más.
    Replaced,
}

type Pending = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<CallResult>>>>;

struct Conn {
    generation: u64,
    out: mpsc::UnboundedSender<Out>,
    pending: Pending,
    /// La clave para los secretos de esta conexión (la del `hello`; ver `browser_secrets.rs`).
    secret_key: Option<crate::browser_secrets::SecretKey>,
}

/// Un trabajo para otro equipo (`browser_call`, `browser_tools`): su resultado, cuando lo hay,
/// ya serializado (`{"ok": …}` o `{"error", "code"}`).
struct Job {
    result: watch::Receiver<Option<Arc<Vec<u8>>>>,
    cancel: Arc<Notify>,
    last: Instant,
}

/// Lo que va llegando con `browser_put` para un trabajo.
struct Put {
    data: Vec<u8>,
    last: Instant,
}

/// Una lista de herramientas de una extensión: la que mandó un navegador (`browser`, del equipo
/// de clave `machine`) con su versión.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolsFile {
    pub hash: String,
    /// Cuándo llegó (ms).
    pub at: u64,
    pub tools: Value,
    pub version: String,
    pub browser: String,
    pub machine: String,
}

impl ToolsFile {
    /// ¿Es la de esa huella?
    fn matches(&self, stamp: &ToolsStamp) -> bool {
        self.hash == stamp.hash
            && self.version == stamp.version
            && self.browser == stamp.browser
            && self.machine == stamp.machine
    }
}

/// Lo que se guarda en `browser_tools.json`: la última lista de cada navegador de aquí y la que
/// vale para el grupo (`current`, la que ven las sesiones).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ToolsStore {
    #[serde(default)]
    own: BTreeMap<String, ToolsFile>,
    #[serde(default)]
    current: Option<ToolsFile>,
}

/// Topes de la lista de herramientas de una extensión.
pub const MAX_TOOLS: usize = 64;
pub const MAX_TOOLS_BYTES: usize = 256 * 1024;

/// ¿Vale la lista? Un array de hasta `MAX_TOOLS` herramientas con nombre `[a-z0-9_]{1,64}`,
/// `inputSchema` objeto y descripción de texto (si la hay), en `MAX_TOOLS_BYTES` como mucho.
pub fn check_tools(tools: &Value) -> Result<(), String> {
    let Some(list) = tools.as_array() else {
        return Err("no es una lista".into());
    };
    if list.len() > MAX_TOOLS {
        return Err(format!("más de {MAX_TOOLS} herramientas"));
    }
    if tools.to_string().len() > MAX_TOOLS_BYTES {
        return Err(format!("pasa de {} KB", MAX_TOOLS_BYTES / 1024));
    }
    let mut seen = HashSet::new();
    for t in list {
        let name = t.get("name").and_then(Value::as_str).unwrap_or("");
        let ok_name = (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !ok_name {
            return Err(format!("nombre no válido: {name:?}"));
        }
        if !seen.insert(name) {
            return Err(format!("{name} repetida"));
        }
        if !t.get("inputSchema").is_some_and(Value::is_object) {
            return Err(format!("{name}: inputSchema no es un objeto"));
        }
        if t.get("description").is_some_and(|d| !d.is_string()) {
            return Err(format!("{name}: la descripción no es texto"));
        }
    }
    Ok(())
}

/// Los navegadores de este nido: sus conexiones, sus herramientas y los trabajos de otros equipos.
pub struct Browsers {
    conns: std::sync::Mutex<HashMap<String, Conn>>,
    generation: AtomicU64,
    next_id: AtomicU64,
    timings: std::sync::Mutex<Timings>,
    tools_path: std::path::PathBuf,
    tools: std::sync::Mutex<ToolsStore>,
    /// El hash de la lista que vale: cambia cuando cambia ella.
    tools_rev: watch::Sender<String>,
    /// Lo conectado cambia (para quien espere a un navegador).
    connected_rev: watch::Sender<u64>,
    /// Los trabajos de otros equipos, por `<clave del equipo>:<id>`.
    jobs: std::sync::Mutex<HashMap<String, Job>>,
    puts: std::sync::Mutex<HashMap<String, Put>>,
    /// Las llamadas en curso de las sesiones de aquí, por `<sesión>:<id de la llamada>`, para
    /// cancelarlas.
    calls: std::sync::Mutex<HashMap<String, Arc<Notify>>>,
    /// Los equipos (su clave) de los navegadores que usó cada sesión de aquí: a ellos se les
    /// dice `session_closed` al borrarla.
    used: std::sync::Mutex<HashMap<String, HashSet<String>>>,
}

const NO_HUB: &str = "este equipo no está conectado al hub";
const PEER_SILENT: &str = "el otro equipo no contesta";

impl Browsers {
    pub fn load(tools_path: std::path::PathBuf) -> Self {
        // Es una copia de lo que mandan las extensiones: si no se entiende (otro formato), se
        // empieza de cero y vuelve con la próxima lista.
        let tools: ToolsStore = match std::fs::read(&tools_path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|_| {
                eprintln!(
                    "nido: {} no se entiende; se empieza sin listas de herramientas",
                    tools_path.display()
                );
                ToolsStore::default()
            }),
            Err(_) => ToolsStore::default(),
        };
        let hash = tools
            .current
            .as_ref()
            .map(|t| t.hash.clone())
            .unwrap_or_default();
        Self {
            conns: Default::default(),
            generation: AtomicU64::new(1),
            next_id: AtomicU64::new(1),
            timings: Default::default(),
            tools_path,
            tools: std::sync::Mutex::new(tools),
            tools_rev: watch::Sender::new(hash),
            connected_rev: watch::Sender::new(0),
            jobs: Default::default(),
            puts: Default::default(),
            calls: Default::default(),
            used: Default::default(),
        }
    }

    pub fn timings(&self) -> Timings {
        *self.timings.lock().expect("plazos")
    }

    /// Para las pruebas: otros plazos.
    pub fn set_timings(&self, t: Timings) {
        *self.timings.lock().expect("plazos") = t;
    }

    /// ¿Está conectado ahora?
    pub fn connected(&self, id: &str) -> bool {
        self.conns.lock().expect("conexiones").contains_key(id)
    }

    /// La clave para los secretos de la conexión del navegador `id`: `None` si no está
    /// conectado; `Some(None)` si su extensión no mandó ninguna (o no valía).
    pub fn secret_key(&self, id: &str) -> Option<Option<crate::browser_secrets::SecretKey>> {
        self.conns
            .lock()
            .expect("conexiones")
            .get(id)
            .map(|c| c.secret_key.clone())
    }

    /// Avisa de cada cambio de lo conectado.
    pub fn watch_connected(&self) -> watch::Receiver<u64> {
        self.connected_rev.subscribe()
    }

    /// La lista que vale para el grupo (la que ven las sesiones).
    pub fn tools(&self) -> Option<ToolsFile> {
        self.tools.lock().expect("herramientas").current.clone()
    }

    /// La última lista del navegador `id` de aquí.
    pub fn own_tools(&self, id: &str) -> Option<ToolsFile> {
        self.tools
            .lock()
            .expect("herramientas")
            .own
            .get(id)
            .cloned()
    }

    pub fn watch_tools(&self) -> watch::Receiver<String> {
        self.tools_rev.subscribe()
    }

    fn save_tools(&self, store: &ToolsStore) {
        if let Ok(b) = serde_json::to_vec(store)
            && let Err(e) = crate::sys::write_private_atomic(&self.tools_path, &b)
        {
            eprintln!("nido: no se pudo guardar la lista de herramientas del navegador: {e}");
        }
    }

    /// Apunta la última lista de un navegador de aquí; `false` si ya era esa (misma huella y
    /// versión).
    fn set_own(&self, file: ToolsFile) -> bool {
        let mut store = self.tools.lock().expect("herramientas");
        if store
            .own
            .get(&file.browser)
            .is_some_and(|c| c.hash == file.hash && c.version == file.version)
        {
            return false;
        }
        store.own.insert(file.browser.clone(), file);
        self.save_tools(&store);
        true
    }

    /// Olvida la lista de un navegador de aquí (quitado).
    fn forget_own(&self, id: &str) {
        let mut store = self.tools.lock().expect("herramientas");
        if store.own.remove(id).is_some() {
            self.save_tools(&store);
        }
    }

    /// Cambia la lista que vale para el grupo (o ninguna).
    pub fn set_current(&self, file: Option<ToolsFile>) {
        let hash = file.as_ref().map(|f| f.hash.clone()).unwrap_or_default();
        {
            let mut store = self.tools.lock().expect("herramientas");
            if store.current == file {
                return;
            }
            store.current = file;
            self.save_tools(&store);
        }
        self.tools_rev.send_replace(hash);
    }

    /// La sesión `session` (de aquí) usó un navegador del equipo de clave `machine`.
    fn note_used(&self, session: &str, machine: &str) {
        self.used
            .lock()
            .expect("usados")
            .entry(session.to_owned())
            .or_default()
            .insert(machine.to_owned());
    }

    /// Manda `msg` a todos los navegadores conectados.
    fn broadcast(&self, msg: &Value) {
        let text = msg.to_string();
        for c in self.conns.lock().expect("conexiones").values() {
            let _ = c.out.send(Out::Text(text.clone()));
        }
    }

    /// Cierra la conexión de un navegador quitado (`unauthorized`).
    pub(crate) fn kick(&self, id: &str) {
        if let Some(c) = self.conns.lock().expect("conexiones").get(id) {
            let _ = c.out.send(Out::Kick);
        }
    }

    /// Manda una llamada a un navegador conectado aquí y espera su resultado, hasta el plazo o
    /// hasta que `cancel` avise. Al vencer o cancelarse, manda `cancel` a la extensión (una vez).
    pub async fn call_local(
        &self,
        browser: &str,
        session: &str,
        session_name: &str,
        tool: &str,
        input: Value,
        cancel: &Notify,
    ) -> CallResult {
        self.call_local_as(browser, session, session_name, tool, input, cancel, None)
            .await
    }

    /// Como `call_local`, con el id del `tool_call` que se pida (el de un sobre sellado: ver
    /// `browser_secrets::SEALED_IDS`). Si ya hay una llamada en curso con ese id, falla.
    #[allow(clippy::too_many_arguments)]
    pub async fn call_local_as(
        &self,
        browser: &str,
        session: &str,
        session_name: &str,
        tool: &str,
        input: Value,
        cancel: &Notify,
        call_id: Option<u64>,
    ) -> CallResult {
        let wait = deadline(&self.timings(), tool, &input);
        let id = call_id.unwrap_or_else(|| self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        let (out, pending) = {
            let conns = self.conns.lock().expect("conexiones");
            let Some(c) = conns.get(browser) else {
                return Err(not_connected(browser));
            };
            let mut p = c.pending.lock().expect("pendientes");
            if p.contains_key(&id) {
                return Err(fail(StatusCode::CONFLICT, "ya hay una llamada con ese id"));
            }
            p.insert(id, tx);
            drop(p);
            (c.out.clone(), c.pending.clone())
        };
        let mut guard = CallGuard {
            id,
            out: out.clone(),
            pending,
            done: false,
        };
        let msg = json!({"type": "tool_call", "id": id, "session": session,
            "session_name": session_name, "tool": tool, "input": input});
        if out.send(Out::Text(msg.to_string())).is_err() {
            guard.done = true;
            return Err(fail(StatusCode::BAD_GATEWAY, LOST));
        }
        let r = tokio::select! {
            r = rx => {
                guard.done = true;
                r.unwrap_or_else(|_| Err(fail(StatusCode::BAD_GATEWAY, LOST)))
            }
            _ = tokio::time::sleep(wait) => Err(fail(StatusCode::GATEWAY_TIMEOUT, TIMED_OUT)),
            _ = cancel.notified() => Err(fail(StatusCode::CONFLICT, CANCELLED)),
        };
        // Lo vencido o cancelado manda `cancel` al soltar la guarda.
        drop(guard);
        r
    }
}

/// Una llamada en curso: si se suelta sin resultado (plazo, cancelación, la petición se fue),
/// sale de las pendientes y se manda `cancel` a la extensión. Solo una vez: lo que ya salió de las
/// pendientes (por el resultado o porque se cortó la conexión) no se cancela.
struct CallGuard {
    id: u64,
    out: mpsc::UnboundedSender<Out>,
    pending: Pending,
    done: bool,
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if self
            .pending
            .lock()
            .expect("pendientes")
            .remove(&self.id)
            .is_some()
        {
            let msg = json!({"type": "cancel", "id": self.id});
            let _ = self.out.send(Out::Text(msg.to_string()));
        }
    }
}

fn not_connected(browser: &str) -> Fail {
    fail(
        StatusCode::CONFLICT,
        format!("el navegador {browser} no está conectado"),
    )
}

/// La huella de una lista de herramientas (como la serializa serde_json, con las claves en
/// orden).
pub fn tools_hash(tools: &Value) -> String {
    let d = sha2::Sha256::digest(tools.to_string().as_bytes());
    d[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// Un texto como `tool_result`.
pub fn text_result(text: &str, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "is_error": is_error})
}

// ---------- El WebSocket de la extensión ----------

/// El dispositivo «browser» del token de la petición, si lo es.
fn browser_of(st: &AppState, headers: &HeaderMap) -> Option<e2e::Phone> {
    let given = crate::auth::bearer(headers)?;
    st.phones
        .lock()
        .expect("teléfonos")
        .by_token(given)
        .filter(|p| p.scope == Scope::Browser)
        .cloned()
}

/// `GET /api/v1/browser`: solo con el token de un navegador emparejado.
pub async fn ws(
    ws: WebSocketUpgrade,
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(phone) = browser_of(&st, &headers) else {
        return error(
            StatusCode::FORBIDDEN,
            "solo una extensión de navegador emparejada (nido browser pair)",
        );
    };
    ws.max_message_size(WS_LIMIT)
        .max_frame_size(WS_LIMIT)
        .on_upgrade(move |socket| run(st, socket, phone.id))
}

#[derive(Deserialize)]
struct Head {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    id: Value,
}

fn call_id(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.parse().ok())
}

async fn run(st: Arc<AppState>, socket: WebSocket, id: String) {
    use futures_util::{SinkExt, StreamExt};
    let t = st.browsers.timings();
    let (mut tx, mut rx) = socket.split();
    // Primero el `hello`.
    let hello = tokio::time::timeout(t.idle, async {
        while let Some(Ok(m)) = rx.next().await {
            match m {
                Message::Text(text) => return serde_json::from_str::<Value>(&text).ok(),
                Message::Close(_) => return None,
                _ => {}
            }
        }
        None
    })
    .await;
    let Ok(Some(hello)) = hello else {
        return;
    };
    if hello.get("type").and_then(Value::as_str) != Some("hello") {
        let _ = tx
            .send(Message::Text(
                json!({"type": "error", "code": "bad_hello"})
                    .to_string()
                    .into(),
            ))
            .await;
        return;
    }
    let secret_key = hello
        .get("secret_key")
        .and_then(crate::browser_secrets::SecretKey::parse);
    if hello.get("secret_key").is_some() && secret_key.is_none() {
        eprintln!("nido: la clave para secretos del navegador {id} no vale; sin secretos");
    }
    let version: String = hello
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(32)
        .collect();
    // Quitado mientras tanto.
    let still = || {
        st.phones
            .lock()
            .expect("teléfonos")
            .list()
            .iter()
            .any(|p| p.id == id && p.scope == Scope::Browser)
    };
    if !still() {
        let _ = tx.send(Message::Text(unauthorized().into())).await;
        return;
    }
    let group: Vec<Value> = st
        .group
        .members()
        .into_iter()
        .map(|m| json!({"id": m.id, "name": m.name}))
        .collect();
    let welcome = json!({"type": "welcome", "group": group,
        "machine": st.host_name(), "browser_id": id});
    if tx
        .send(Message::Text(welcome.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let generation = st.browsers.generation.fetch_add(1, Ordering::Relaxed);
    let pending: Pending = Default::default();
    {
        let mut conns = st.browsers.conns.lock().expect("conexiones");
        if let Some(old) = conns.insert(
            id.clone(),
            Conn {
                generation,
                out: out_tx,
                pending: pending.clone(),
                secret_key,
            },
        ) {
            let _ = old.out.send(Out::Replaced);
        }
    }
    // Quitado justo entre la comprobación y apuntarlo (el `kick` de `remove` no lo vio): fuera.
    if !still() {
        {
            let mut conns = st.browsers.conns.lock().expect("conexiones");
            if conns.get(&id).is_some_and(|c| c.generation == generation) {
                conns.remove(&id);
            }
        }
        let _ = tx.send(Message::Text(unauthorized().into())).await;
        return;
    }
    st.browsers.connected_rev.send_modify(|r| *r += 1);
    let mut last = tokio::time::Instant::now();
    loop {
        tokio::select! {
            m = rx.next() => {
                let Some(Ok(m)) = m else { break };
                last = tokio::time::Instant::now();
                match m {
                    Message::Text(text) => {
                        if let Some(reply) = on_text(&st, &pending, &id, &version, &text) {
                            let _ = tx.send(Message::Text(reply.into())).await;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            o = out_rx.recv() => match o {
                Some(Out::Text(s)) => {
                    if tx.send(Message::Text(s.into())).await.is_err() {
                        break;
                    }
                }
                Some(Out::Kick) => {
                    let _ = tx.send(Message::Text(unauthorized().into())).await;
                    break;
                }
                Some(Out::Replaced) | None => break,
            },
            _ = tokio::time::sleep_until(last + t.idle) => break,
        }
    }
    {
        let mut conns = st.browsers.conns.lock().expect("conexiones");
        if conns.get(&id).is_some_and(|c| c.generation == generation) {
            conns.remove(&id);
        }
    }
    // Lo que esperaba por esta conexión falla ya (se sueltan los que esperan).
    pending.lock().expect("pendientes").clear();
    st.browsers.connected_rev.send_modify(|r| *r += 1);
    let _ = tx.close().await;
}

fn unauthorized() -> String {
    json!({"type": "error", "code": "unauthorized"}).to_string()
}

/// Un mensaje de texto de la extensión; lo que haya que contestarle.
fn on_text(
    st: &AppState,
    pending: &Pending,
    browser: &str,
    version: &str,
    text: &str,
) -> Option<String> {
    if text.len() > MAX_RESULT {
        // Solo se mira de quién es, para decírselo a la sesión.
        if let Ok(h) = serde_json::from_str::<Head>(text)
            && h.kind == "tool_result"
            && let Some(id) = call_id(&h.id)
            && let Some(tx) = pending.lock().expect("pendientes").remove(&id)
        {
            let _ = tx.send(Err(fail(StatusCode::PAYLOAD_TOO_LARGE, TOO_BIG)));
        }
        return None;
    }
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return None;
    };
    match v.get("type").and_then(Value::as_str) {
        Some("ping") => Some(json!({"type": "pong"}).to_string()),
        Some("tool_list") => {
            let tools = v.get("tools").cloned().unwrap_or(Value::Null);
            // Con una versión que no lo es (o con números de más), el navegador sigue, pero su
            // lista no se publica: no podría fijarse para siempre con una versión inflada.
            let checked = if crate::group::valid_version(version) {
                check_tools(&tools)
            } else {
                Err(format!("versión no válida: {version:?}"))
            };
            match checked {
                Ok(()) => tools_arrived(st, browser, tools, version),
                Err(e) => eprintln!("nido: lista de herramientas del navegador no válida: {e}"),
            }
            None
        }
        Some("tool_result") => {
            let id = call_id(v.get("id").unwrap_or(&Value::Null))?;
            let tx = pending.lock().expect("pendientes").remove(&id)?;
            let result = json!({
                "content": v.get("content").cloned().unwrap_or_else(|| json!([])),
                "is_error": v.get("is_error").and_then(Value::as_bool).unwrap_or(false),
            });
            let _ = tx.send(Ok(result));
            None
        }
        _ => None,
    }
}

/// Llegó una lista de herramientas (ya comprobada) del navegador `browser` de aquí: si es otra
/// (u otra versión), sustituye a la suya de antes y se cuenta su huella al grupo, que decide
/// cuál vale (`group::tools_winner`).
fn tools_arrived(st: &AppState, browser: &str, tools: Value, version: &str) {
    let hash = tools_hash(&tools);
    let at = crate::group::now_ms();
    let machine = st.group.own_key.clone();
    let file = ToolsFile {
        hash: hash.clone(),
        at,
        tools,
        version: version.to_owned(),
        browser: browser.to_owned(),
        machine: machine.clone(),
    };
    if !st.browsers.set_own(file) {
        return;
    }
    st.group.set_browser_tools(ToolsStamp {
        hash,
        at,
        machine,
        version: version.to_owned(),
        browser: browser.to_owned(),
    });
    st.group_changed();
    settle_tools(st);
}

/// Pone al día la lista que vale aquí con la que vale en el grupo, sin pedir nada a otro
/// equipo: la de un navegador de aquí, ninguna, o fuera la de un navegador que ya no cuenta
/// (quitado). Si vale la de otro equipo, la trae `sync_tools`. Devuelve la que falta traer.
pub fn settle_tools(st: &AppState) -> Option<ToolsStamp> {
    let Some(w) = st.group.browser_tools() else {
        st.browsers.set_current(None);
        return None;
    };
    let current = st.browsers.tools();
    if current.as_ref().is_some_and(|c| c.matches(&w)) {
        return None;
    }
    if w.machine == st.group.own_key {
        let own = st.browsers.own_tools(&w.browser).filter(|f| f.matches(&w));
        st.browsers.set_current(own);
        return None;
    }
    // La de antes, si era de un navegador que ya no cuenta, fuera ya.
    let alive = st.group.snapshot().browser_tools;
    if current.as_ref().is_some_and(|c| {
        !alive
            .iter()
            .any(|t| c.browser == t.browser && c.machine == t.machine)
    }) {
        st.browsers.set_current(None);
    }
    Some(w)
}

/// Un navegador de aquí deja de estar: su lista, fuera (y la que vale, al día).
pub fn forget_tools(st: &AppState, id: &str) {
    st.browsers.forget_own(id);
    settle_tools(st);
}

// ---------- Los navegadores del grupo ----------

/// Un navegador del grupo, como lo ven la CLI y las sesiones.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Listed {
    pub id: String,
    pub name: String,
    /// El nombre de su equipo y su id en el hub.
    pub machine: String,
    pub machine_id: String,
    pub connected: bool,
    /// Su equipo no contestó (no se sabe si está conectado).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// El elegido por la sesión que pregunta.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub selected: bool,
    /// La clave de su equipo (no sale).
    #[serde(skip)]
    pub machine_key: String,
}

/// Los navegadores de este equipo según su registro de dispositivos: id y nombre.
fn local_browsers(st: &AppState) -> Vec<(String, String, u64)> {
    st.phones
        .lock()
        .expect("teléfonos")
        .list()
        .iter()
        .filter(|p| p.scope == Scope::Browser)
        .map(|p| (p.id.clone(), p.name.clone(), p.added))
        .collect()
}

/// Los navegadores del grupo (vivos y de equipos vivos), con si están conectados: los de aquí,
/// mirando sus conexiones; los de otros equipos, preguntándoles (`browser_list`).
pub async fn list(st: &AppState) -> Vec<Listed> {
    let me = Machine::of(st);
    let own = st.group.own_key.clone();
    let mut out: Vec<Listed> = Vec::new();
    // Los de aquí, del registro (aunque aún no estén en el grupo).
    for (id, name, _) in local_browsers(st) {
        out.push(Listed {
            connected: st.browsers.connected(&id),
            id,
            name,
            machine: me.name.clone(),
            machine_id: me.key().to_owned(),
            error: None,
            selected: false,
            machine_key: own.clone(),
        });
    }
    let entries: Vec<_> = st
        .group
        .browsers()
        .into_iter()
        .filter(|b| !b.removed && b.machine != own)
        .collect();
    let mut asked: Vec<&Member> = me
        .others
        .iter()
        .filter(|m| entries.iter().any(|b| b.machine == m.key))
        .collect();
    asked.dedup_by(|a, b| a.key == b.key);
    let answers = futures_util::future::join_all(asked.iter().map(|m| async move {
        let r = tokio::time::timeout(
            crate::mcp_api::FAN_OUT,
            st.peer_member(m, "browser_list", json!({})),
        )
        .await;
        let r = match r {
            Ok(r) => r.map_err(crate::mcp_api::peer_fail),
            Err(_) => Err(fail(StatusCode::GATEWAY_TIMEOUT, PEER_SILENT)),
        };
        (*m, r)
    }))
    .await;
    for b in entries {
        let Some(m) = me.others.iter().find(|m| m.key == b.machine) else {
            continue; // su equipo ya no está en el grupo
        };
        let answer = answers.iter().find(|(a, _)| a.key == m.key).map(|x| &x.1);
        let (connected, error) = match answer {
            Some(Ok(v)) => (
                v.get("browsers")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|x| x["id"] == b.id.as_str() && x["connected"] == true),
                None,
            ),
            Some(Err(f)) => (false, Some(crate::i18n::tr(&f.1))),
            None => (false, None),
        };
        out.push(Listed {
            id: b.id,
            name: b.name,
            machine: Machine::name_of(m),
            machine_id: m.id.clone(),
            connected,
            error,
            selected: false,
            machine_key: m.key.clone(),
        });
    }
    out
}

/// Los navegadores del grupo sin preguntar a nadie: los de aquí con si están conectados; los de
/// otros equipos, como conectados (si no lo están, lo dirá su equipo al llamarlos).
fn known_all(st: &AppState) -> Vec<Listed> {
    let me = Machine::of(st);
    let reaches = st.reaches_peers();
    let own = st.group.own_key.clone();
    let mut out: Vec<Listed> = local_browsers(st)
        .into_iter()
        .map(|(id, name, _)| Listed {
            connected: st.browsers.connected(&id),
            id,
            name,
            machine: me.name.clone(),
            machine_id: me.key().to_owned(),
            error: None,
            selected: false,
            machine_key: own.clone(),
        })
        .collect();
    for b in st.group.browsers() {
        if b.removed || b.machine == own {
            continue;
        }
        let Some(m) = me.others.iter().find(|m| m.key == b.machine) else {
            continue;
        };
        // Sin hub no se llega a ningún otro equipo: el error, al momento. Con hub se va directo
        // (`remote_call` ya reintenta): un fallo pasajero no deja el navegador sin usar.
        let error = (!reaches).then_some(NO_HUB);
        out.push(Listed {
            id: b.id,
            name: b.name,
            machine: Machine::name_of(m),
            machine_id: m.id.clone(),
            connected: error.is_none(),
            error: error.map(crate::i18n::tr),
            selected: false,
            machine_key: m.key.clone(),
        });
    }
    out
}

/// El navegador `id`, sin preguntar a nadie (ver `known_all`). `None` si ya no está en el grupo.
pub fn known(st: &AppState, id: &str) -> Option<Listed> {
    known_all(st).into_iter().find(|b| b.id == id)
}

/// Si está conectado de verdad: el de aquí ya se sabe; el de otro equipo, preguntando solo a
/// ese equipo.
async fn refresh(st: &AppState, b: &mut Listed) {
    if b.machine_key == st.group.own_key {
        return;
    }
    let Some(m) = st
        .group
        .others()
        .into_iter()
        .find(|m| m.key == b.machine_key)
    else {
        return;
    };
    let r = tokio::time::timeout(
        crate::mcp_api::FAN_OUT,
        st.peer_member(&m, "browser_list", json!({})),
    )
    .await;
    match r {
        Ok(Ok(v)) => {
            b.connected = v
                .get("browsers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|x| x["id"] == b.id.as_str() && x["connected"] == true);
        }
        Ok(Err(e)) => {
            b.connected = false;
            b.error = Some(crate::i18n::tr(&crate::mcp_api::peer_fail(e).1));
        }
        Err(_) => {
            b.connected = false;
            b.error = Some(crate::i18n::tr(PEER_SILENT));
        }
    }
}

/// El navegador de una sesión: el elegido (directo a él, sin preguntar al grupo) o, si no eligió,
/// el único conectado del grupo (preguntando a todos).
pub async fn target_of(st: &AppState, choice: Option<&str>) -> Result<Listed, Fail> {
    match choice {
        Some(id) => {
            let b = known(st, id).map(|b| vec![b]).unwrap_or_default();
            pick(Some(id), &b).cloned()
        }
        None => pick(None, &list(st).await).cloned(),
    }
}

/// El navegador de una sesión en `list`: el que eligió, o el único conectado del grupo.
pub fn pick<'a>(choice: Option<&str>, list: &'a [Listed]) -> Result<&'a Listed, Fail> {
    if let Some(id) = choice {
        let Some(b) = list.iter().find(|b| b.id == id) else {
            return Err(fail(
                StatusCode::NOT_FOUND,
                format!("el navegador {id} ya no está emparejado: elige otro con select_browser"),
            ));
        };
        if !b.connected {
            let msg = match &b.error {
                Some(e) => format!("el navegador {} ({}) no está conectado: {e}", b.name, b.id),
                None => format!("el navegador {} ({}) no está conectado", b.name, b.id),
            };
            return Err(fail(StatusCode::CONFLICT, msg));
        }
        return Ok(b);
    }
    if list.is_empty() {
        return Err(fail(StatusCode::NOT_FOUND, NO_BROWSERS));
    }
    let on: Vec<&Listed> = list.iter().filter(|b| b.connected).collect();
    match on[..] {
        [b] => Ok(b),
        [] => Err(fail(
            StatusCode::CONFLICT,
            "ningún navegador del grupo está conectado ahora",
        )),
        _ => Err(fail(
            StatusCode::CONFLICT,
            format!(
                "hay varios navegadores conectados ({}): elige uno con select_browser",
                described(&on)
            ),
        )),
    }
}

fn described(list: &[&Listed]) -> String {
    list.iter()
        .map(|b| format!("{} «{}» ({})", b.id, b.name, b.machine))
        .collect::<Vec<_>>()
        .join(", ")
}

/// El navegador que pide una sesión (`select_browser`): por id, o por nombre si solo uno se
/// llama así.
pub fn find<'a>(list: &'a [Listed], want: &str) -> Result<&'a Listed, Fail> {
    let want = want.trim();
    if let Some(b) = list.iter().find(|b| b.id == want) {
        return Ok(b);
    }
    let named: Vec<&Listed> = list
        .iter()
        .filter(|b| b.name.eq_ignore_ascii_case(want))
        .collect();
    match named[..] {
        [b] => Ok(b),
        [] if list.is_empty() => Err(fail(StatusCode::NOT_FOUND, NO_BROWSERS)),
        [] => Err(fail(
            StatusCode::NOT_FOUND,
            format!("no hay ningún navegador «{want}» en el grupo"),
        )),
        _ => Err(fail(
            StatusCode::BAD_REQUEST,
            format!("hay varios navegadores «{want}»: usa su id"),
        )),
    }
}

/// Quita un navegador: el de aquí deja de poder entrar y se cierra su conexión; el de otro
/// equipo queda dado de baja en el grupo (su equipo lo quita al enterarse).
pub fn remove(st: &AppState, id: &str) -> Result<(), Fail> {
    let here = local_browsers(st).iter().any(|b| b.0 == id);
    if here {
        st.phones
            .lock()
            .expect("teléfonos")
            .remove(id)
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        st.browsers.kick(id);
        st.hub.unsession(id);
    }
    let in_group = st.group.remove_browser(id);
    // Su lista, fuera: vale la de otro navegador vivo (o ninguna).
    forget_tools(st, id);
    if !here && !in_group {
        return Err(fail(
            StatusCode::NOT_FOUND,
            "no hay ningún navegador con ese id",
        ));
    }
    st.group_changed();
    Ok(())
}

/// Le cambia el nombre, aquí y en el grupo.
pub fn rename(st: &AppState, id: &str, name: &str) -> Result<(), Fail> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 60 {
        return Err(fail(StatusCode::BAD_REQUEST, "nombre no válido"));
    }
    let here = local_browsers(st).iter().any(|b| b.0 == id);
    if here {
        st.phones
            .lock()
            .expect("teléfonos")
            .rename(id, name)
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    let entry = st
        .group
        .browsers()
        .into_iter()
        .find(|b| b.id == id && !b.removed);
    match entry {
        Some(b) => st.group.set_browser(id, &b.machine, name),
        None if here => st.group.set_browser(id, &st.group.own_key, name),
        None => {
            return Err(fail(
                StatusCode::NOT_FOUND,
                "no hay ningún navegador con ese id",
            ));
        }
    }
    st.group_changed();
    Ok(())
}

/// Pone al día los navegadores de aquí con el grupo: los dados de baja en otro equipo salen de
/// aquí; los renombrados allí, renombrados; y los de aquí que el grupo no tiene, al grupo.
pub fn reconcile(st: &AppState) {
    let own = st.group.own_key.clone();
    let entries = st.group.browsers();
    let mut changed = false;
    for (id, name, _) in local_browsers(st) {
        match entries.iter().find(|b| b.id == id && b.machine == own) {
            // Dado de baja desde otro equipo (aunque su reloj vaya atrasado: el id es de este
            // emparejamiento, así que la baja es de él).
            Some(b) if b.removed => {
                let _ = st.phones.lock().expect("teléfonos").remove(&id);
                st.browsers.kick(&id);
                st.hub.unsession(&id);
                forget_tools(st, &id);
                eprintln!("nido: navegador quitado desde otro equipo: {name}");
            }
            Some(b) if b.name != name => {
                let _ = st.phones.lock().expect("teléfonos").rename(&id, &b.name);
            }
            Some(_) => {}
            None => {
                st.group.set_browser(&id, &own, &name);
                changed = true;
            }
        }
    }
    if changed {
        st.group_changed();
    }
}

/// Lo de fondo: poner al día los navegadores con el grupo cuando cambia, y traer la lista de
/// herramientas de otro equipo si la suya es más nueva.
pub fn spawn(st: Arc<AppState>) {
    let weak = Arc::downgrade(&st);
    tokio::spawn(async move {
        let mut rev = st.group.subscribe();
        loop {
            reconcile(&st);
            sync_tools(&st).await;
            if rev.changed().await.is_err() {
                return;
            }
        }
    });
    // Los trabajos de otros equipos que nadie vuelve a pedir, fuera aunque no llegue nada más.
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(30));
        loop {
            every.tick().await;
            let Some(st) = weak.upgrade() else { return };
            sweep(&st.browsers);
        }
    });
}

/// Pone al día la lista que vale aquí y, si es la de un navegador de otro equipo, se la pide.
pub async fn sync_tools(st: &AppState) {
    let Some(w) = settle_tools(st) else {
        return;
    };
    let Some(m) = st.group.others().into_iter().find(|m| m.key == w.machine) else {
        return;
    };
    match fetch_tools(st, &m, &w.browser).await {
        Ok(file)
            if file.matches(&w)
                && file.hash == tools_hash(&file.tools)
                && crate::group::valid_version(&file.version)
                && check_tools(&file.tools).is_ok() =>
        {
            // Que no haya cambiado mientras tanto.
            if st.group.browser_tools().as_ref() == Some(&w) {
                st.browsers.set_current(Some(file));
            }
        }
        Ok(_) => eprintln!("nido: la lista de herramientas de {} no cuadra", m.name),
        Err(f) => eprintln!(
            "nido: no se pudo traer la lista de herramientas de {}: {}",
            m.name, f.1
        ),
    }
}

async fn fetch_tools(st: &AppState, m: &Member, browser: &str) -> Result<ToolsFile, Fail> {
    let job = new_job_id();
    let r = st
        .peer_member(m, "browser_tools", json!({"job": job, "browser": browser}))
        .await
        .map_err(crate::mcp_api::peer_fail)?;
    let out = finished(st, m, &job, r).await?;
    serde_json::from_value(out).map_err(|_| bad_reply())
}

fn bad_reply() -> Fail {
    fail(
        StatusCode::BAD_GATEWAY,
        "respuesta no válida del otro equipo",
    )
}

fn new_job_id() -> String {
    let mut b = [0u8; 12];
    let _ = getrandom::fill(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ---------- Llamar: aquí o en otro equipo ----------

/// Llama a `tool` en el navegador `target` de parte de la sesión `session` (de aquí), con el plazo
/// de la herramienta, hasta que `cancel` avise.
pub async fn call_on(
    st: &AppState,
    target: &Listed,
    session: &crate::registry::Session,
    tool: &str,
    input: Value,
    cancel: &Notify,
) -> CallResult {
    call_on_as(st, target, session, tool, input, cancel, None).await
}

/// Como `call_on`, con el id del `tool_call` (el de un sobre sellado): aquí o en el equipo del
/// navegador (`call_id` en `browser_call`).
#[allow(clippy::too_many_arguments)]
pub async fn call_on_as(
    st: &AppState,
    target: &Listed,
    session: &crate::registry::Session,
    tool: &str,
    input: Value,
    cancel: &Notify,
    call_id: Option<u64>,
) -> CallResult {
    let me = Machine::of(st);
    st.browsers.note_used(&session.id, &target.machine_key);
    if target.machine_key == st.group.own_key {
        return st
            .browsers
            .call_local_as(
                &target.id,
                &me.address(&session.id),
                &session.name,
                tool,
                input,
                cancel,
                call_id,
            )
            .await;
    }
    let Some(m) = me.others.iter().find(|m| m.key == target.machine_key) else {
        return Err(fail(
            StatusCode::NOT_FOUND,
            "el equipo de ese navegador ya no está en el grupo",
        ));
    };
    let wait = deadline(&st.browsers.timings(), tool, &input);
    remote_call(
        st, m, &target.id, session, tool, input, cancel, wait, call_id,
    )
    .await
}

/// Una llamada a un navegador de otro equipo, en un trabajo (ver el diseño): la entrada grande en
/// trozos (`browser_put`), `browser_call`, `browser_wait` hasta que acabe y el resultado en trozos
/// (`browser_chunk`) si no cupo.
#[allow(clippy::too_many_arguments)]
async fn remote_call(
    st: &AppState,
    m: &Member,
    browser: &str,
    session: &crate::registry::Session,
    tool: &str,
    input: Value,
    cancel: &Notify,
    wait: Duration,
    call_id: Option<u64>,
) -> CallResult {
    let job = new_job_id();
    let raw = serde_json::to_vec(&input).unwrap_or_default();
    if raw.len() > MAX_INPUT {
        return Err(fail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "la entrada de la herramienta pasa de 10 MB",
        ));
    }
    // Si se deja a medias (cancelada, vencida, con error o porque se corta la petición), B lo
    // suelta: `browser_cancel`, en segundo plano.
    let mut abandon = Abandon {
        st: st.this(),
        m: m.clone(),
        job: job.clone(),
    };
    let mut params = json!({"job": job, "browser_id": browser, "session": session.id,
        "session_name": session.name, "tool": tool});
    if let Some(id) = call_id {
        params["call_id"] = id.into();
    }
    if raw.len() > INLINE_MAX {
        let upload = async {
            for (i, piece) in raw.chunks(CHUNK).enumerate() {
                let p = json!({"job": job, "offset": i * CHUNK, "data": B64.encode(piece)});
                st.peer_member(m, "browser_put", p)
                    .await
                    .map_err(crate::mcp_api::peer_fail)?;
            }
            Ok::<(), Fail>(())
        };
        tokio::select! {
            r = upload => r?,
            _ = cancel.notified() => return Err(fail(StatusCode::CONFLICT, CANCELLED)),
        }
        params["put"] = true.into();
    } else {
        params["input"] = input;
    }
    // El plazo es para la herramienta; bajar el resultado a trozos va aparte.
    let give_up = tokio::time::Instant::now() + wait + PEER_WAIT;
    let work = async {
        let mut r = st.peer_member(m, "browser_call", params).await;
        let mut silent = 0;
        loop {
            match r {
                Ok(v) if v.get("done") == Some(&Value::Bool(true)) => return Ok(v),
                Ok(_) => silent = 0,
                // Sin respuesta: puede que lo recibiera. Se sigue esperando (nunca se repite: un
                // clic no se repite); si no lo recibió, dirá que no hay ese trabajo. Si sigue sin
                // contestar, fuera.
                Err((502, e)) => {
                    silent += 1;
                    if silent >= 3 {
                        return Err(crate::mcp_api::peer_fail((502, e)));
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(e) => return Err(crate::mcp_api::peer_fail(e)),
            }
            r = st.peer_member(m, "browser_wait", json!({"job": job})).await;
        }
    };
    let done = tokio::select! {
        r = work => r?,
        _ = cancel.notified() => return Err(fail(StatusCode::CONFLICT, CANCELLED)),
        _ = tokio::time::sleep_until(give_up) => {
            return Err(fail(StatusCode::GATEWAY_TIMEOUT, TIMED_OUT));
        }
    };
    // Acabado en B: ya no hay nada que cancelar.
    abandon.st = None;
    finished(st, m, &job, done).await.and_then(job_output)
}

/// Un trabajo en otro equipo que se deja a medias: al soltarse, `browser_cancel`.
struct Abandon {
    st: Option<Arc<AppState>>,
    m: Member,
    job: String,
}

impl Drop for Abandon {
    fn drop(&mut self) {
        let Some(st) = self.st.take() else { return };
        let (m, job) = (self.m.clone(), std::mem::take(&mut self.job));
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = st
                    .peer_member(&m, "browser_cancel", json!({"job": job}))
                    .await;
            });
        }
    }
}

/// Lo que trae un trabajo acabado (`{done: true, result}` o `{done: true, size}`): el resultado,
/// pidiendo los trozos si no cupo.
async fn finished(st: &AppState, m: &Member, job: &str, v: Value) -> Result<Value, Fail> {
    if let Some(r) = v.get("result") {
        return Ok(r.clone());
    }
    let size = v
        .get("size")
        .and_then(Value::as_u64)
        .ok_or_else(bad_reply)? as usize;
    if size > WS_LIMIT * 2 {
        return Err(bad_reply());
    }
    let mut data = Vec::with_capacity(size);
    while data.len() < size {
        let c = st
            .peer_member(
                m,
                "browser_chunk",
                json!({"job": job, "offset": data.len()}),
            )
            .await
            .map_err(crate::mcp_api::peer_fail)?;
        let piece = c
            .get("data")
            .and_then(Value::as_str)
            .and_then(|d| B64.decode(d).ok())
            .filter(|p| !p.is_empty())
            .ok_or_else(bad_reply)?;
        data.extend_from_slice(&piece);
    }
    serde_json::from_slice(&data).map_err(|_| bad_reply())
}

/// El resultado de un trabajo (`{"ok": …}` o `{"error", "code"}`) como resultado de la llamada.
fn job_output(v: Value) -> CallResult {
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        let code = v
            .get("code")
            .and_then(Value::as_u64)
            .and_then(|c| u16::try_from(c).ok())
            .unwrap_or(502);
        return Err(crate::mcp_api::peer_fail((code, e.to_owned())));
    }
    v.get("ok").cloned().ok_or_else(bad_reply)
}

/// Al borrar una sesión de aquí: `session_closed` a los navegadores que usó (los de aquí, en el
/// momento; los de otros equipos, por `browser_session_closed`).
pub fn session_gone(st: &AppState, id: &str) {
    let Some(machines) = st.browsers.used.lock().expect("usados").remove(id) else {
        return;
    };
    let me = Machine::of(st);
    for key in machines {
        if key == st.group.own_key {
            st.browsers
                .broadcast(&json!({"type": "session_closed", "session": me.address(id)}));
        } else if let Some(m) = me.others.iter().find(|m| m.key == key).cloned()
            && let Some(st) = st.this()
        {
            let id = id.to_owned();
            tokio::spawn(async move {
                let _ = st
                    .peer_member(&m, "browser_session_closed", json!({"session": id}))
                    .await;
            });
        }
    }
}

// ---------- Lo que piden otros equipos (`MODE_PEER`) ----------

/// Los métodos de navegador de `MODE_PEER`; `None` si `method` no es uno de ellos.
pub async fn peer_call(
    st: &AppState,
    member: &Member,
    method: &str,
    params: &Value,
) -> Option<e2e::PeerResult> {
    let r = match method {
        "browser_list" => Ok(
            json!({"browsers": local_browsers(st).into_iter().map(|(id, name, _)| {
            json!({"id": id, "name": name, "connected": st.browsers.connected(&id)})
        }).collect::<Vec<_>>()}),
        ),
        "browser_tools" => peer_tools(st, member, params),
        // La clave de la conexión de un navegador de aquí, para sellarle un secreto.
        "browser_secret_key" => {
            let id = params
                .get("browser_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            match (
                st.browsers.secret_key(id),
                crate::browser_secrets::pairing(st, id),
            ) {
                // Con su identidad (la huella de su clave estática): la aprobación va ligada a
                // ella, no a la clave de la conexión, que cambia.
                (Some(Some(k)), Some((paired, identity))) => {
                    let mut v = k.to_json();
                    v["paired_at"] = paired.into();
                    v["identity"] = identity.into();
                    Ok(v)
                }
                (Some(None), _) => Err((
                    409,
                    "la extensión de este navegador no admite secretos (actualiza nido-chrome)"
                        .into(),
                )),
                _ => Err((409, format!("el navegador {id} no está conectado"))),
            }
        }
        "browser_put" => peer_put(st, member, params),
        "browser_call" => peer_start(st, member, params).await,
        "browser_wait" => peer_wait_job(st, member, params).await,
        "browser_chunk" => peer_chunk(st, member, params),
        "browser_cancel" => {
            let key = job_key(member, params);
            if let Some(j) = st.browsers.jobs.lock().expect("trabajos").get(&key) {
                j.cancel.notify_one();
            }
            Ok(json!({}))
        }
        "browser_session_closed" => {
            let id = params.get("session").and_then(Value::as_str).unwrap_or("");
            let id = id.rsplit('/').next().unwrap_or(id);
            if !id.is_empty() {
                st.browsers.broadcast(
                    &json!({"type": "session_closed", "session": format!("{}/{id}", member.id)}),
                );
            }
            Ok(json!({}))
        }
        _ => return None,
    };
    Some(r)
}

fn job_key(member: &Member, params: &Value) -> String {
    let job = params.get("job").and_then(Value::as_str).unwrap_or("");
    format!("{}:{job}", member.key)
}

fn valid_job(params: &Value) -> Result<(), (u16, String)> {
    let job = params.get("job").and_then(Value::as_str).unwrap_or("");
    if job.is_empty() || job.len() > 64 {
        return Err((400, "falta el trabajo".into()));
    }
    Ok(())
}

/// Topes de lo que guarda este equipo para otro (por su clave): trabajos, subidas a medias y
/// bytes (subidas y resultados); y de todo junto.
pub const MAX_JOBS_PER_MACHINE: usize = 16;
pub const MAX_PUTS_PER_MACHINE: usize = 4;
pub const MAX_BYTES_PER_MACHINE: usize = 32 * 1024 * 1024;
pub const MAX_BYTES_TOTAL: usize = 96 * 1024 * 1024;

const TOO_MUCH: &str = "demasiados trabajos de navegador en curso desde ese equipo";

/// Lo que cuenta en bytes, como poco, cada trabajo acabado que se guarda: así su número también
/// tiene tope, aunque sus resultados sean pequeños.
const JOB_OVERHEAD: usize = 4096;

/// Lo que ocupa lo de `prefix` (`<clave>:`), o todo con `""`: los trabajos que siguen en marcha,
/// las subidas y los bytes. Los trabajos acabados (se guardan `job_keep` por si hay que volver a
/// pedir el resultado) solo cuentan en bytes: si contaran en el tope de trabajos, una sesión que
/// hace más de `MAX_JOBS_PER_MACHINE` cosas en ese rato se quedaría sin poder seguir.
fn held(b: &Browsers, prefix: &str) -> (usize, usize, usize) {
    let mut bytes = 0;
    let jobs = {
        let jobs = b.jobs.lock().expect("trabajos");
        jobs.iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .filter(|(_, j)| match j.result.borrow().as_ref() {
                Some(r) => {
                    bytes += r.len().max(JOB_OVERHEAD);
                    false
                }
                None => true,
            })
            .count()
    };
    let puts = {
        let puts = b.puts.lock().expect("subidas");
        puts.iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(_, p)| bytes += p.data.len())
            .count()
    };
    (jobs, puts, bytes)
}

/// ¿Cabe algo más de `member`: otro trabajo (`job`), otra subida (`put`) o `more` bytes?
fn room(
    b: &Browsers,
    member: &Member,
    job: bool,
    put: bool,
    more: usize,
) -> Result<(), (u16, String)> {
    let (jobs, puts, bytes) = held(b, &format!("{}:", member.key));
    let (_, _, total) = held(b, "");
    if (job && jobs >= MAX_JOBS_PER_MACHINE)
        || (put && puts >= MAX_PUTS_PER_MACHINE)
        || bytes + more > MAX_BYTES_PER_MACHINE
        || total + more > MAX_BYTES_TOTAL
    {
        return Err((429, TOO_MUCH.into()));
    }
    Ok(())
}

/// Fuera lo acabado y leído hace más de `job_keep`, y lo subido a medias y olvidado.
fn sweep(b: &Browsers) {
    let keep = b.timings().job_keep;
    let now = Instant::now();
    b.jobs
        .lock()
        .expect("trabajos")
        .retain(|_, j| j.result.borrow().is_none() || now.saturating_duration_since(j.last) < keep);
    b.puts
        .lock()
        .expect("subidas")
        .retain(|_, p| now.saturating_duration_since(p.last) < keep);
}

fn peer_put(st: &AppState, member: &Member, params: &Value) -> e2e::PeerResult {
    valid_job(params)?;
    sweep(&st.browsers);
    let key = job_key(member, params);
    let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let data = params
        .get("data")
        .and_then(Value::as_str)
        .and_then(|d| B64.decode(d).ok())
        .ok_or((400, "trozo no válido".to_owned()))?;
    let new = !st.browsers.puts.lock().expect("subidas").contains_key(&key);
    room(&st.browsers, member, false, new, data.len())?;
    let mut puts = st.browsers.puts.lock().expect("subidas");
    let p = puts.entry(key).or_insert_with(|| Put {
        data: Vec::new(),
        last: Instant::now(),
    });
    if offset != p.data.len() {
        return Err((409, format!("se esperaba el trozo en {}", p.data.len())));
    }
    if p.data.len() + data.len() > MAX_INPUT {
        return Err((413, "la entrada de la herramienta pasa de 10 MB".into()));
    }
    p.data.extend_from_slice(&data);
    p.last = Instant::now();
    Ok(json!({"size": p.data.len()}))
}

/// Lo que se contesta de un trabajo: si acabó, su resultado (dentro si cabe; si no, su tamaño);
/// si no, que sigue.
fn job_reply(result: Option<&Arc<Vec<u8>>>) -> Value {
    match result {
        None => json!({"done": false}),
        Some(r) if r.len() <= INLINE_MAX => match serde_json::from_slice::<Value>(r) {
            Ok(v) => json!({"done": true, "result": v}),
            Err(_) => json!({"done": true, "size": r.len()}),
        },
        Some(r) => json!({"done": true, "size": r.len()}),
    }
}

/// Un trabajo con el resultado ya puesto (la lista de herramientas).
fn store_done(st: &AppState, key: String, out: Vec<u8>) -> Arc<Vec<u8>> {
    let out = Arc::new(out);
    let (tx, rx) = watch::channel(Some(out.clone()));
    drop(tx);
    st.browsers.jobs.lock().expect("trabajos").insert(
        key,
        Job {
            result: rx,
            cancel: Arc::new(Notify::new()),
            last: Instant::now(),
        },
    );
    out
}

fn peer_tools(st: &AppState, member: &Member, params: &Value) -> e2e::PeerResult {
    valid_job(params)?;
    sweep(&st.browsers);
    let browser = params.get("browser").and_then(Value::as_str).unwrap_or("");
    let Some(file) = st.browsers.own_tools(browser) else {
        return Err((404, "este equipo no tiene la lista de herramientas".into()));
    };
    // La lista tal cual (sin el `{"ok": …}` de los resultados de las llamadas).
    let bare = serde_json::to_vec(&file).map_err(|e| (500, e.to_string()))?;
    room(&st.browsers, member, true, false, bare.len())?;
    let out = store_done(st, job_key(member, params), bare);
    Ok(job_reply(Some(&out)))
}

async fn peer_start(st: &AppState, member: &Member, params: &Value) -> e2e::PeerResult {
    valid_job(params)?;
    sweep(&st.browsers);
    let key = job_key(member, params);
    // Repetido (no debería): no se vuelve a llamar, se espera al que hay.
    if st
        .browsers
        .jobs
        .lock()
        .expect("trabajos")
        .contains_key(&key)
    {
        return peer_wait_job(st, member, params).await;
    }
    let s = |k: &str| {
        params
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let browser = s("browser_id");
    let tool = s("tool");
    let session_id = s("session");
    let session_id = session_id
        .rsplit('/')
        .next()
        .unwrap_or(&session_id)
        .to_owned();
    if tool.is_empty() || session_id.is_empty() {
        return Err((400, "faltan la herramienta o la sesión".into()));
    }
    if !local_browsers(st).iter().any(|b| b.0 == browser) {
        return Err((404, "ese navegador no está en este equipo".into()));
    }
    room(&st.browsers, member, true, false, 0)?;
    let input = if params.get("put") == Some(&Value::Bool(true)) {
        let p = st.browsers.puts.lock().expect("subidas").remove(&key);
        let p = p.ok_or((400, "falta la entrada subida".to_owned()))?;
        serde_json::from_slice(&p.data).map_err(|_| (400, "entrada no válida".to_owned()))?
    } else {
        params.get("input").cloned().unwrap_or_else(|| json!({}))
    };
    // La sesión es del equipo que pide, por su id en el grupo: no lo que él diga.
    let session = format!("{}/{session_id}", member.id);
    let session_name = s("session_name");
    // El id que eligió quien selló (ver `browser_secrets::SEALED_IDS`): nunca uno del contador.
    let call_id = match params.get("call_id") {
        None => None,
        Some(v) => match v.as_u64() {
            Some(id) if crate::browser_secrets::SEALED_IDS.contains(&id) => Some(id),
            _ => return Err((400, "id de llamada no válido".into())),
        },
    };
    let (tx, rx) = watch::channel(None);
    let cancel = Arc::new(Notify::new());
    st.browsers.jobs.lock().expect("trabajos").insert(
        key,
        Job {
            result: rx,
            cancel: cancel.clone(),
            last: Instant::now(),
        },
    );
    let this = st.this();
    let asker = member.clone();
    tokio::spawn(async move {
        let Some(st) = this else { return };
        let r = st
            .browsers
            .call_local_as(
                &browser,
                &session,
                &session_name,
                &tool,
                input,
                &cancel,
                call_id,
            )
            .await;
        let v = match r {
            Ok(v) => json!({"ok": v}),
            Err(f) => json!({"error": f.1, "code": f.0.as_u16()}),
        };
        let mut out = serde_json::to_vec(&v).unwrap_or_default();
        // El resultado también cuenta en el tope de ese equipo: si no cabe, se queda el error.
        if let Err((code, e)) = room(&st.browsers, &asker, false, false, out.len()) {
            out = serde_json::to_vec(&json!({"error": e, "code": code})).unwrap_or_default();
        }
        let _ = tx.send(Some(Arc::new(out)));
    });
    peer_wait_job(st, member, params).await
}

async fn peer_wait_job(st: &AppState, member: &Member, params: &Value) -> e2e::PeerResult {
    valid_job(params)?;
    let key = job_key(member, params);
    let rx = {
        let mut jobs = st.browsers.jobs.lock().expect("trabajos");
        let Some(j) = jobs.get_mut(&key) else {
            return Err((404, NO_JOB.into()));
        };
        j.last = Instant::now();
        j.result.clone()
    };
    let hold = st.browsers.timings().peer_hold;
    let mut rx = rx;
    let _ = tokio::time::timeout(hold, rx.wait_for(Option::is_some)).await;
    let out = rx.borrow().clone();
    if let Some(j) = st.browsers.jobs.lock().expect("trabajos").get_mut(&key) {
        j.last = Instant::now();
    }
    Ok(job_reply(out.as_ref()))
}

fn peer_chunk(st: &AppState, member: &Member, params: &Value) -> e2e::PeerResult {
    valid_job(params)?;
    let key = job_key(member, params);
    let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let out = {
        let mut jobs = st.browsers.jobs.lock().expect("trabajos");
        let Some(j) = jobs.get_mut(&key) else {
            return Err((404, NO_JOB.into()));
        };
        j.last = Instant::now();
        j.result.borrow().clone()
    };
    let Some(out) = out else {
        return Err((409, "el trabajo no ha acabado".into()));
    };
    if offset >= out.len() {
        return Err((400, "más allá del final".into()));
    }
    let end = (offset + CHUNK).min(out.len());
    Ok(json!({"data": B64.encode(&out[offset..end]), "size": out.len()}))
}

// ---------- La API local ----------

#[derive(Deserialize, Default)]
pub struct PairReq {
    #[serde(default)]
    name: Option<String>,
}

/// Dónde escucha el canal cifrado directo de este nido, para el código de la extensión: la de
/// este equipo (`ws://127.0.0.1:<puerto>`) y las de la LAN o la VPN (`ws://…`). Sin ruta: la
/// extensión pone `/api/v1/e2e`, como la app con las de `u`.
pub fn local_addrs(st: &AppState) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(a) = st.paths.server {
        out.push(format!("ws://{a}"));
    }
    for d in st.direct.get().into_iter().flatten() {
        let ws = d
            .strip_prefix("http://")
            .map_or_else(|| d.clone(), |rest| format!("ws://{rest}"));
        if !out.contains(&ws) {
            out.push(ws);
        }
    }
    out
}

/// `POST /api/v1/browsers/pair`: el código de emparejar de una extensión (alcance «browser»).
pub async fn api_pair(State(st): State<Arc<AppState>>, body: Option<Json<PairReq>>) -> Response {
    let name = body.and_then(|Json(b)| b.name);
    let direct = st.direct.get().cloned().unwrap_or_default();
    let hub = st.hub.pair_info();
    let hub_ref = hub.as_ref().map(|(u, id)| (u.as_str(), id.as_str()));
    let local = local_addrs(&st);
    let offer = st
        .pairing()
        .offer_browser(st.identity(), &direct, hub_ref, &local, name);
    Json(json!({
        "uri": offer.uri,
        "expires": offer.expires,
        "hub": hub.map(|(u, _)| u),
        "local": local,
    }))
    .into_response()
}

/// La sesión que llama, si la petición dice una (`X-Nido-Session`) y es de aquí.
async fn asking_session(st: &AppState, headers: &HeaderMap) -> Option<crate::registry::Session> {
    let id = headers
        .get("x-nido-session")?
        .to_str()
        .ok()?
        .trim()
        .to_owned();
    st.registry.lock().await.get(&id).cloned()
}

/// `GET /api/v1/browsers`: los del grupo; con `X-Nido-Session`, con el elegido por esa sesión.
pub async fn api_list(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let mut list = list(&st).await;
    if let Some(s) = asking_session(&st, &headers).await {
        let chosen = s.browser.clone();
        let auto = chosen.is_none() && list.iter().filter(|b| b.connected).count() == 1;
        for b in &mut list {
            b.selected = match &chosen {
                Some(c) => *c == b.id,
                None => auto && b.connected,
            };
        }
    }
    Json(json!({"browsers": list})).into_response()
}

pub async fn api_remove(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match remove(&st, &id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(f) => f.into_response(),
    }
}

#[derive(Deserialize)]
pub struct RenameReq {
    name: String,
}

pub async fn api_rename(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<RenameReq>,
) -> Response {
    match rename(&st, &id, &req.name) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(f) => f.into_response(),
    }
}

#[derive(Deserialize, Default)]
pub struct ToolsQuery {
    /// El hash que ya tiene quien pregunta: si sigue siendo ese, se espera (hasta 25 s) a que
    /// cambie.
    #[serde(default)]
    since: Option<String>,
}

/// Lo que retiene `GET /api/v1/browsers/tools?since=` si no cambia la lista.
pub const TOOLS_HOLD: Duration = Duration::from_secs(25);

/// `GET /api/v1/browsers/tools`: la última lista de herramientas (`{hash, tools}`; sin lista,
/// `hash` vacío y `tools: []`).
pub async fn api_tools(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<ToolsQuery>,
) -> Response {
    if let Err(f) = crate::mcp_api::main_token(&st, &headers) {
        return f.into_response();
    }
    let mut rev = st.browsers.watch_tools();
    if q.since.is_none() {
        sync_tools(&st).await;
    }
    if let Some(since) = q.since {
        let _ = tokio::time::timeout(TOOLS_HOLD, rev.wait_for(|h| *h != since)).await;
    }
    let out = match st.browsers.tools() {
        Some(t) => json!({"hash": t.hash, "tools": t.tools}),
        None => json!({"hash": "", "tools": []}),
    };
    Json(out).into_response()
}

#[derive(Deserialize)]
struct SelectReq {
    browser: String,
    #[serde(default)]
    focus: bool,
}

/// `POST /api/v1/browsers/select`: la sesión elige un navegador (`focus`: y lo trae al frente).
pub async fn api_select(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let session = match crate::mcp_api::authorize(&st, &headers).await {
        Ok(s) => s,
        Err(f) => return f.into_response(),
    };
    let req: SelectReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("argumentos no válidos: {e}"),
            );
        }
    };
    // Sin preguntar a todo el grupo: lo que se sabe de él, y luego solo a su equipo.
    let list = known_all(&st);
    let mut b = match find(&list, &req.browser) {
        Ok(b) => b.clone(),
        Err(f) => return f.into_response(),
    };
    refresh(&st, &mut b).await;
    b.selected = true;
    let saved = st
        .registry
        .lock()
        .await
        .update(&session.id, |s| s.browser = Some(b.id.clone()));
    if let Err(e) = saved {
        return error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let mut out = json!({"selected": b});
    if req.focus {
        let r = if b.connected {
            call_on(&st, &b, &session, "focus_window", json!({}), &Notify::new()).await
        } else {
            Err(not_connected(&b.id))
        };
        out["focus"] = match r {
            Ok(v) => v,
            Err(f) => text_result(&crate::i18n::tr(&f.1), true),
        };
    }
    Json(out).into_response()
}

#[derive(Deserialize)]
struct CallReq {
    /// El id de la llamada (de `nido mcp-browser`), para cancelarla.
    #[serde(default)]
    call: Option<String>,
    tool: String,
    #[serde(default)]
    input: Value,
}

/// `POST /api/v1/browsers/call`: una herramienta de la extensión en el navegador de la sesión.
/// Devuelve el `tool_result` (`{content, is_error}`).
pub async fn api_call(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let session = match crate::mcp_api::authorize(&st, &headers).await {
        Ok(s) => s,
        Err(f) => return f.into_response(),
    };
    let req: CallReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("argumentos no válidos: {e}"),
            );
        }
    };
    let input = if req.input.is_null() {
        json!({})
    } else {
        req.input
    };
    // Las de los secretos son de nido: la sesión no las manda a la extensión (ver
    // `browser_secrets.rs`). `fill_secret` es la de nido.
    if req.tool == "secret_target"
        || (req.tool == "browser_batch" && crate::browser_secrets::mentions_internal(&input))
    {
        return error(
            StatusCode::BAD_REQUEST,
            format!("«{}» no se puede llamar desde una sesión", req.tool),
        );
    }
    // Cancelable desde ya (mientras se busca el navegador, también); y fuera de `calls` al acabar
    // o si se corta la petición.
    let cancel = Arc::new(Notify::new());
    let _registered = req.call.as_ref().map(|c| {
        let key = format!("{}:{c}", session.id);
        st.browsers
            .calls
            .lock()
            .expect("llamadas")
            .insert(key.clone(), cancel.clone());
        Registered {
            st: st.clone(),
            key,
        }
    });
    let target = tokio::select! {
        t = target_of(&st, session.browser.as_deref()) => t,
        _ = cancel.notified() => Err(fail(StatusCode::CONFLICT, CANCELLED)),
    };
    let target = match target {
        Ok(b) => b,
        Err(f) => return f.into_response(),
    };
    let r = if req.tool == "fill_secret" {
        crate::browser_secrets::fill(&st, &target, &session, input, &cancel).await
    } else {
        call_on(&st, &target, &session, &req.tool, input, &cancel).await
    };
    match r {
        Ok(v) => Json(v).into_response(),
        Err(f) => f.into_response(),
    }
}

/// Una llamada apuntada en `calls` (para cancelarla): se quita al soltarse.
struct Registered {
    st: Arc<AppState>,
    key: String,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.st
            .browsers
            .calls
            .lock()
            .expect("llamadas")
            .remove(&self.key);
    }
}

#[derive(Deserialize)]
struct CancelReq {
    call: String,
}

/// `POST /api/v1/browsers/cancel`: la sesión se interrumpió (`notifications/cancelled`).
pub async fn api_cancel(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let session = match crate::mcp_api::authorize(&st, &headers).await {
        Ok(s) => s,
        Err(f) => return f.into_response(),
    };
    let req: CancelReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("argumentos no válidos: {e}"),
            );
        }
    };
    let key = format!("{}:{}", session.id, req.call);
    let found = st.browsers.calls.lock().expect("llamadas").remove(&key);
    if let Some(n) = &found {
        n.notify_one();
    }
    Json(json!({"cancelled": found.is_some()})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(id: &str, name: &str, connected: bool) -> Listed {
        Listed {
            id: id.into(),
            name: name.into(),
            machine: "equipo".into(),
            machine_id: "eq".into(),
            connected,
            error: None,
            selected: false,
            machine_key: "k".into(),
        }
    }

    #[test]
    fn picking_a_browser() {
        let none: Vec<Listed> = vec![];
        assert_eq!(pick(None, &none).unwrap_err().1, NO_BROWSERS);
        let one = vec![listed("a1", "casa", true), listed("b2", "trabajo", false)];
        assert_eq!(pick(None, &one).unwrap().id, "a1");
        // Elegido y desconectado: error, sin cambiar a otro.
        let e = pick(Some("b2"), &one).unwrap_err();
        assert!(e.1.contains("no está conectado"), "{}", e.1);
        assert!(pick(Some("zz"), &one).unwrap_err().1.contains("ya no está"));
        let two = vec![listed("a1", "casa", true), listed("b2", "trabajo", true)];
        let e = pick(None, &two).unwrap_err();
        assert!(e.1.contains("select_browser") && e.1.contains("a1") && e.1.contains("b2"));
        assert_eq!(pick(Some("b2"), &two).unwrap().id, "b2");
        let off = vec![listed("a1", "casa", false)];
        assert!(pick(None, &off).unwrap_err().1.contains("conectado"));
    }

    #[test]
    fn finding_by_id_or_name() {
        let l = vec![listed("a1", "Casa", true), listed("b2", "casa", false)];
        assert_eq!(find(&l, "b2").unwrap().id, "b2");
        assert!(find(&l, "casa").unwrap_err().1.contains("usa su id"));
        let l = vec![listed("a1", "Casa", true)];
        assert_eq!(find(&l, "casa").unwrap().id, "a1");
        assert!(find(&l, "otro").is_err());
    }

    #[test]
    fn long_calls_get_more_time() {
        let t = Timings::default();
        assert_eq!(deadline(&t, "navigate", &json!({})), t.call);
        assert_eq!(deadline(&t, "gif_creator", &json!({})), t.long_call);
        assert_eq!(deadline(&t, "browser_batch", &json!({})), t.long_call);
        assert_eq!(
            deadline(&t, "computer", &json!({"action": "wait"})),
            t.long_call
        );
        assert_eq!(
            deadline(&t, "computer", &json!({"action": "click"})),
            t.call
        );
    }

    /// Lo que va entre equipos cabe en un mensaje `MODE_PEER`: un trozo en base64 y un resultado
    /// de `INLINE_MAX`, con su envoltorio, en la respuesta; y un trozo de `browser_put` en la
    /// petición.
    #[test]
    fn what_goes_between_machines_fits() {
        let chunk = json!({"ok": {"data": B64.encode(vec![0xffu8; CHUNK]), "size": 10_000_000u64}});
        assert!(
            chunk.to_string().len() <= e2e::PEER_ROOM,
            "{}",
            chunk.to_string().len()
        );
        let inline = "x".repeat(INLINE_MAX - 2);
        let r = json!({"ok": {"done": true, "result": inline}});
        assert!(r.to_string().len() <= e2e::PEER_ROOM);
        let put = json!({"method": "browser_put", "params": {"job": "a".repeat(64),
            "offset": 10_000_000u64, "data": B64.encode(vec![0u8; CHUNK])}, "at": 1u64 << 50});
        // El primer mensaje del IK lleva dos claves y dos etiquetas (96) más el modo.
        assert!(put.to_string().len() + 97 <= e2e::MAX_MSG);
    }

    #[test]
    fn a_job_reply_holds_what_fits() {
        assert_eq!(job_reply(None), json!({"done": false}));
        let small = Arc::new(br#"{"ok":{"content":[],"is_error":false}}"#.to_vec());
        assert_eq!(
            job_reply(Some(&small)),
            json!({"done": true, "result": {"ok": {"content": [], "is_error": false}}})
        );
        let big = Arc::new(format!("{{\"ok\":\"{}\"}}", "x".repeat(INLINE_MAX)).into_bytes());
        assert_eq!(
            job_reply(Some(&big)),
            json!({"done": true, "size": big.len()})
        );
    }

    /// Lo que se guarda para otro equipo tiene tope: trabajos, subidas y bytes por equipo.
    #[test]
    fn jobs_of_other_machines_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let b = Browsers::load(dir.path().join("browser_tools.json"));
        let member = |key: &str| Member {
            id: key.into(),
            key: key.into(),
            name: key.into(),
            at: 0,
            removed: false,
        };
        let (a, other) = (member("A"), member("B"));
        let job = |b: &Browsers, key: String, size: usize| {
            let (tx, rx) = watch::channel(Some(Arc::new(vec![0u8; size])));
            drop(tx);
            b.jobs.lock().unwrap().insert(
                key,
                Job {
                    result: rx,
                    cancel: Arc::default(),
                    last: Instant::now(),
                },
            );
        };
        // En marcha (sin resultado): los que cuentan en el tope de trabajos.
        let mut running = Vec::new();
        for i in 0..MAX_JOBS_PER_MACHINE {
            assert!(room(&b, &a, true, false, 0).is_ok());
            let (tx, rx) = watch::channel(None);
            running.push(tx);
            b.jobs.lock().unwrap().insert(
                format!("A:{i}"),
                Job {
                    result: rx,
                    cancel: Arc::default(),
                    last: Instant::now(),
                },
            );
        }
        assert_eq!(room(&b, &a, true, false, 0).unwrap_err().0, 429);
        assert!(room(&b, &other, true, false, 0).is_ok());
        for i in 0..MAX_PUTS_PER_MACHINE {
            b.puts.lock().unwrap().insert(
                format!("B:p{i}"),
                Put {
                    data: vec![0; 10],
                    last: Instant::now(),
                },
            );
        }
        assert!(room(&b, &other, false, true, 0).is_err());
        assert!(room(&b, &other, false, false, 1).is_ok());
        assert!(room(&b, &other, false, false, MAX_BYTES_PER_MACHINE).is_err());
        job(&b, "C:big".into(), MAX_BYTES_TOTAL - 100);
        assert!(room(&b, &member("D"), true, false, 1000).is_err());
    }

    /// El tope de trabajos es de los que siguen en marcha: los acabados (que se guardan un rato
    /// por si hay que volver a pedir el resultado) no lo llenan, o una sesión que hace más de 16
    /// cosas en el navegador de otro equipo en dos minutos se quedaría parada.
    #[test]
    fn finished_jobs_do_not_fill_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let b = Browsers::load(dir.path().join("browser_tools.json"));
        let a = Member {
            id: "A".into(),
            key: "A".into(),
            name: "A".into(),
            at: 0,
            removed: false,
        };
        for i in 0..MAX_JOBS_PER_MACHINE * 4 {
            assert!(room(&b, &a, true, false, 0).is_ok(), "trabajo {i}");
            let (tx, rx) = watch::channel(Some(Arc::new(vec![0u8; 10])));
            drop(tx);
            b.jobs.lock().unwrap().insert(
                format!("A:done{i}"),
                Job {
                    result: rx,
                    cancel: Arc::default(),
                    last: Instant::now(),
                },
            );
        }
        // Los que siguen en marcha sí tienen tope.
        let mut senders = Vec::new();
        for i in 0..MAX_JOBS_PER_MACHINE {
            assert!(room(&b, &a, true, false, 0).is_ok());
            let (tx, rx) = watch::channel(None);
            senders.push(tx);
            b.jobs.lock().unwrap().insert(
                format!("A:run{i}"),
                Job {
                    result: rx,
                    cancel: Arc::default(),
                    last: Instant::now(),
                },
            );
        }
        assert_eq!(room(&b, &a, true, false, 0).unwrap_err().0, 429);
    }

    /// Un `browser_tools.json` de otro formato (el de una versión anterior de la rama, una sola
    /// lista) no impide arrancar: se empieza sin listas.
    #[test]
    fn an_old_tools_file_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("browser_tools.json");
        let old = json!({"hash": "h", "at": 1, "tools": [], "version": "0.1.0"});
        std::fs::write(&path, old.to_string()).unwrap();
        let b = Browsers::load(path.clone());
        assert!(b.tools_rev.borrow().is_empty());
        assert!(b.own_tools("h").is_none());
        std::fs::write(&path, "[1, 2]").unwrap();
        assert!(Browsers::load(path).tools_rev.borrow().is_empty());
    }

    /// Lo que se acepta como lista de herramientas.
    #[test]
    fn a_tool_list_is_checked() {
        let tool = |name: &str| json!({"name": name, "description": "d", "inputSchema": {}});
        assert!(check_tools(&json!([tool("navigate"), tool("tabs_context_mcp")])).is_ok());
        assert!(check_tools(&json!({"a": 1})).is_err());
        for bad in ["", "Navigate", "a-b", "a b", &"x".repeat(65)] {
            assert!(check_tools(&json!([tool(bad)])).is_err(), "{bad:?}");
        }
        assert!(check_tools(&json!([tool("a"), tool("a")])).is_err());
        assert!(check_tools(&json!([{"name": "a", "inputSchema": "x"}])).is_err());
        assert!(check_tools(&json!([{"name": "a"}])).is_err());
        assert!(check_tools(&json!([{"name": "a", "inputSchema": {}, "description": 3}])).is_err());
        let many: Vec<Value> = (0..=MAX_TOOLS).map(|i| tool(&format!("t{i}"))).collect();
        assert!(check_tools(&json!(many)).is_err());
        let big =
            json!([{"name": "a", "inputSchema": {}, "description": "x".repeat(MAX_TOOLS_BYTES)}]);
        assert!(check_tools(&big).is_err());
    }

    /// Qué lista vale en el grupo: la del navegador vivo de versión mayor; a igual versión, la
    /// que llegó antes. Un navegador cambia la suya con cualquier versión; al quitarlo, vale la
    /// de otro. Las versiones con números de más no valen.
    #[test]
    fn the_tool_list_of_the_group() {
        use crate::group::{BrowserEntry, State, tools_winner, valid_version};
        for ok in ["0.1.0", "1", "9999.0.0.1", "65535.65535.0.1"] {
            assert!(valid_version(ok), "{ok}");
        }
        for bad in [
            "",
            "18446744073709551615",
            "65536.0.0",
            "123456",
            "1.2.3.4.5",
            "1.a",
            "v1",
            "1..2",
        ] {
            assert!(!valid_version(bad), "{bad}");
        }
        let entry = |id: &str, removed: bool| BrowserEntry {
            id: id.into(),
            machine: "m".into(),
            name: id.into(),
            at: 1,
            removed,
        };
        let stamp = |browser: &str, version: &str, hash: &str, at: u64| ToolsStamp {
            hash: hash.into(),
            at,
            machine: "m".into(),
            version: version.into(),
            browser: browser.into(),
        };
        let mut st = State {
            browsers: vec![entry("a", false), entry("b", false)],
            browser_tools: vec![
                stamp("a", "0.2.0", "ha", 10),
                stamp("b", "0.10.0", "hb", 20),
            ],
            ..Default::default()
        };
        assert_eq!(tools_winner(&st).unwrap().browser, "b");
        // A igual versión, la que llegó antes.
        st.browser_tools[0] = stamp("a", "0.10.0", "ha", 30);
        assert_eq!(tools_winner(&st).unwrap().browser, "b");
        // El dueño baja de versión: sigue valiendo la suya si no hay otra mayor.
        st.browser_tools = vec![stamp("b", "0.1.0", "hb2", 40)];
        assert_eq!(tools_winner(&st).unwrap().hash, "hb2");
        // Una versión inflada no cuenta; un navegador quitado tampoco.
        st.browser_tools
            .push(stamp("a", "18446744073709551615", "x", 1));
        assert_eq!(tools_winner(&st).unwrap().browser, "b");
        st.browsers[1].removed = true;
        assert!(tools_winner(&st).is_none());
        // Juntar: la huella de un quitado no entra.
        let mut other = State {
            browsers: vec![entry("a", false), entry("b", true)],
            ..Default::default()
        };
        other.merge(&State {
            browsers: vec![entry("b", false)],
            browser_tools: vec![stamp("b", "0.3.0", "hb3", 50)],
            ..Default::default()
        });
        assert!(other.browser_tools.is_empty());
    }

    #[test]
    fn the_tools_hash_does_not_depend_on_key_order() {
        let a: Value = serde_json::from_str(r#"[{"name":"x","description":"d"}]"#).unwrap();
        let b: Value = serde_json::from_str(r#"[{"description":"d","name":"x"}]"#).unwrap();
        assert_eq!(tools_hash(&a), tools_hash(&b));
        assert_ne!(tools_hash(&a), tools_hash(&json!([])));
    }
}
