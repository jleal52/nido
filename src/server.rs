//! Gestor: registro, restauración, estado de cada sesión y API web.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify, watch};

use crate::claude::{self, Procfs};
use crate::i18n::{self, tr};
use crate::launch::{self, Launcher, Paths};
use crate::proto::{self, Frame, Hello, HistoryRequest, Role, Size};
use crate::registry::{
    AlertRec, ClaudeLink, NoteKind, Registry, RegistryError, Session, new_id, now, now_ms,
};
use crate::{accounts, auth, e2e, hub, prompt, upload};

pub struct AppState {
    pub paths: Paths,
    pub launcher: Launcher,
    pub registry: Mutex<Registry>,
    /// `None` con `--no-auth`.
    pub token: Option<String>,
    /// Solo se escucha en loopback: se exige `Host` local (anti DNS-rebinding).
    pub loopback_only: bool,
    pub uploads: PathBuf,
    pub views: watch::Sender<Listing>,
    pub refresh: Notify,
    /// Último estado de Claude visto en cada sesión, para notar cuándo termina de trabajar.
    last_status: std::sync::Mutex<std::collections::HashMap<String, Option<String>>>,
    /// Las cuentas de Claude de este equipo y su uso.
    pub(crate) accounts: Arc<accounts::Accounts>,
    /// Contestar un menú de Claude es teclear paso a paso: de uno en uno en cada sesión (ver
    /// `turn`).
    turns: std::sync::Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>,
    /// Hasta dónde ha leído cada sesión la conversación de otra (la herramienta `read` del MCP).
    pub(crate) mcp_cursors: crate::mcp_api::Cursors,
    /// Quién contesta con `answer` la pregunta de cada sesión (el `by` de `live`).
    pub(crate) answers: crate::mcp_api::Answers,
    /// Lo que recuerdan `screen`, `type` y `keys` (ver `mcp_api::Acts`).
    pub(crate) acts: crate::mcp_api::Acts,
    /// Los mensajes que esperan a cada sesión (la herramienta `send`) y qué sesiones tienen
    /// channel.
    pub inbox: crate::inbox::Inbox,
    /// Lo que cada sesión de Claude tiene en segundo plano (subagentes, órdenes), según su
    /// pantalla; lo pone al día `spawn_background` cada pocos segundos.
    background: std::sync::Mutex<std::collections::HashMap<String, serde_json::Value>>,
    /// Cuándo se avisó por última vez de que terminó cada sesión (para no avisar dos veces si
    /// termina, sigue y vuelve a terminar en poco tiempo).
    finished_pushed: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// El freno de las alertas que mandan las sesiones: un push por sesión cada 30 s.
    alert_throttle: std::sync::Mutex<AlertThrottle>,
    /// La conexión con el hub: móviles sin VPN y avisos.
    pub hub: Arc<hub::Hub>,
    /// La copia de este nido del tablero de la cuenta (`<data>/board.json`), al día con el hub.
    pub board: Arc<crate::board::BoardCache>,
    /// Lo que `scan` ve pasar (terminó, te necesita), para avisar al móvil.
    alerts: tokio::sync::mpsc::UnboundedSender<Alert>,
    alerts_rx: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Alert>>>,
    /// Canal cifrado con los teléfonos: identidad, QR en vigor y teléfonos emparejados.
    identity: e2e::Identity,
    pairing: e2e::Pairing,
    pub phones: std::sync::Mutex<e2e::Phones>,
    /// La escucha interna en loopback a la que van los flujos del túnel.
    pub tunnel_addr: std::sync::OnceLock<std::net::SocketAddr>,
    /// La escucha interna de los flujos de los navegadores (`serve_browsers`).
    pub browser_addr: std::sync::OnceLock<std::net::SocketAddr>,
    /// Direcciones por las que se llega a nido desde fuera (para el QR).
    pub direct: std::sync::OnceLock<Vec<String>>,
    /// El grupo de equipos y el aviso de que hay que sincronizarlo.
    pub group: crate::group::Group,
    group_dirty: Notify,
    /// Las claves del tablero que había que cambiar (un dispositivo quitado tenía la actual) y
    /// no se pudo, por no poder guardar: el siguiente `apply_group` rota si la actual sigue
    /// siendo una de ellas (`retry_owed`).
    board_rotation_owed: std::sync::Mutex<Vec<String>>,
    /// Las peticiones de otros equipos ya atendidas (`e2e::MODE_PEER`), para no repetirlas.
    peer_replays: e2e::PeerReplays,
    /// Dónde estaba la conversación de cada sesión al encolarle un mensaje (`send`), para saber
    /// si ya contestó (`status`).
    pub(crate) mcp_marks: crate::mcp_api::Marks,
    /// Si vive la sesión madre de otro equipo de una abierta con `open` (un rato).
    pub(crate) mcp_parents: crate::mcp_api::Parents,
    /// Las suscripciones entre sesiones (ver `subscriptions`).
    pub subscriptions: crate::subscriptions::Subscriptions,
    /// Las sesiones que esperan a que haya cupo (ver `quota_wait`).
    pub quota_waits: crate::quota_wait::QuotaWaits,
    /// Los avisos que esperan, callados, a que muera la madre de su sesión: uno por sesión y
    /// tipo (los que lleguen mientras, se juntan con ese).
    quiet: std::sync::Mutex<std::collections::HashSet<(String, AlertKind)>>,
    /// Cómo se llega a otro equipo del grupo: sin nada, por el hub (`peer_member`); en las
    /// pruebas, lo que se ponga con `set_peer_link`.
    peer_link: std::sync::OnceLock<PeerLink>,
    /// Las sesiones que se acaban de arrancar, para mirar su pantalla de arranque (ver
    /// `spawn_startup_watch`), con su bandeja ya retenida mientras tanto.
    launched: tokio::sync::mpsc::UnboundedSender<Launched>,
    launched_rx: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Launched>>>,
    /// Las sesiones de las que ya se avisó, en este arranque, que esperan a que el usuario
    /// confíe en su carpeta (ver `trust_waiting`).
    trust_told: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Las sesiones cuya pantalla de arranque tiene ahora la pregunta de confiar en la carpeta
    /// (ver `AppState::set_trusting`): la lista lo dice (`claude.trusting`).
    trusting: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Los secretos de este equipo (`secret`).
    pub secrets: Arc<crate::secrets::Store>,
    /// Las preguntas de secretos en curso.
    pub asks: crate::secrets::Asks,
    /// Los secretos para el navegador (`fill_secret`, aparte de los de `secret`) y sus
    /// preguntas en curso (ver `browser_secrets.rs`).
    pub browser_secrets: crate::browser_secrets::Store,
    pub browser_asks: crate::browser_secrets::Asks,
    /// Los avisos de emparejado y de equipo nuevo que se han mandado (o intentado), como
    /// «título: texto»: para las pruebas.
    pub paired_pushes: std::sync::Mutex<Vec<String>>,
    /// Los avisos de emparejado y de equipo nuevo que esperan a poder salir (ver `notices.rs`).
    pub pending_notices: crate::notices::Pending,
    /// Lo que las sesiones mandan al usuario (`clipboard`, `send_file`).
    pub outbox: Arc<crate::outbox::Outbox>,
    /// El plan de fases y tareas de cada sesión (`plan_*` del MCP).
    pub plans: Arc<crate::plan::Plans>,
    /// El resumen del plan de las sesiones en sus enlaces del tablero, y el cierre de los de las
    /// que se borran (la tarea, `board_progress::spawn`, la lanza `spawn_scanner`).
    pub progress: crate::board_progress::Progress,
    /// La memoria de la voz (`/api/v1/voice/memory`), en `<state>/voice-memory.json`.
    pub voice_memory: Arc<crate::voice_memory::VoiceMemory>,
    /// La clave y los modelos de utebo/ia de este equipo (ver `utebo.rs`).
    pub utebo: Arc<crate::utebo::Utebo>,
    /// Los modelos que se pueden elegir, como los enseñó el menú de `/model` la última vez que
    /// nido lo abrió (`<state>/models.json`); si nunca, `DEFAULT_MODELS`.
    models: std::sync::Mutex<Vec<String>>,
    /// El modelo de cada sesión según su transcripción: lo pone al día `refresh_models`, fuera
    /// del cerrojo del registro, leyendo solo lo nuevo.
    model_seen: Arc<std::sync::Mutex<std::collections::HashMap<String, ModelSeen>>>,
    /// Que `refresh_models` vaya de uno en uno.
    model_refreshing: Mutex<()>,
    /// Cuánto se tarda en volver a buscar una transcripción que no se encontró (buscar es
    /// recorrer `projects/`).
    model_missing_ttl: std::sync::Mutex<Duration>,
    /// El modelo que nido le puso a cada sesión con `/model`, hasta que Claude conteste.
    model_chosen: std::sync::Mutex<std::collections::HashMap<String, ModelChosen>>,
    /// Los índices de las conversaciones para buscar (`/api/v1/search`).
    pub search: Arc<crate::search::Indexes>,
    /// Que las búsquedas vayan de una en una (la primera hace los índices: las que lleguen
    /// mientras esperan y aprovechan lo hecho; las que se cancelan, ni empiezan). Lo tiene el
    /// hilo que busca: aunque se cancele la petición, la siguiente espera a que acabe.
    searching: Arc<Mutex<()>>,
    /// La cola de Claude de cada transcripción, leída poco a poco (ver `transcript::Queue`).
    queues: std::sync::Mutex<std::collections::HashMap<PathBuf, crate::transcript::Queue>>,
    /// Las sesiones que se están parando con su conversación en un trabajo en segundo plano (ver
    /// `stop_and_wait` y `StopPin`): mientras, el escaneo no les cambia la conversación del
    /// registro.
    stopping: std::sync::Mutex<std::collections::HashMap<String, StopPin>>,
    /// Los demonios de Claude Code que no se pudieron sacar de su sesión (ver `adopt_daemons`).
    /// Cogido mientras se sacan: uno a la vez.
    #[cfg(target_os = "linux")]
    daemon_moves: Arc<std::sync::Mutex<launch::DaemonMoves>>,
    /// Una parada a la vez por sesión (ver `stop_and_wait`).
    stop_locks: std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Un arranque, reinicio, parada o borrado a la vez por sesión (ver `launch_lock`). Si hacen
    /// falta varios: este, luego el de parar (`stop_locks`) y luego el registro, siempre en ese
    /// orden.
    launch_locks: std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// La contraseña del último arranque de cada sesión (`launch_and_wait`): lo que se mira en
    /// segundo plano de uno anterior ya no cuenta (`watch_slow_launch`).
    launch_tokens: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// El propio estado, para lo que sigue en segundo plano desde donde solo se tiene `&self`
    /// (ver `watch_slow_launch`).
    this: std::sync::Weak<AppState>,
    /// Las extensiones de navegador de este equipo: conexiones, herramientas y trabajos de otros
    /// equipos (ver `browser.rs`).
    pub browsers: crate::browser::Browsers,
}

/// La conversación de una sesión, fijada en el registro mientras se para (ver `stop_and_wait`):
/// el visor, al irse su trabajo en segundo plano, puede volver a decir la de antes. Se pone con
/// el registro cogido, junto con la conversación; la quita el escaneo, también con el registro
/// cogido, cuando su guardián (`holder`) ya no está o es otro (parada o relanzada de verdad), o
/// si la parada se dejó a medias (`released`: ver `PinGuard`).
#[derive(Debug)]
struct StopPin {
    holder: u32,
    released: bool,
}

/// Mientras dura la parada. Si se suelta antes de mandar parar al guardián (se canceló la
/// petición o algo falló), la marca queda soltada y el escaneo la quita; si no (`commit`), sigue
/// hasta que el guardián se va.
struct PinGuard<'a> {
    st: &'a AppState,
    id: String,
    committed: bool,
}

impl PinGuard<'_> {
    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for PinGuard<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Some(p) = self.st.stopping.lock().expect("parando").get_mut(&self.id)
        {
            p.released = true;
        }
    }
}

/// Los modelos que se ofrecen si nido aún no ha visto el menú de `/model` (también valen como
/// petición: casan con la primera opción que empiece así).
pub const DEFAULT_MODELS: [&str; 4] = ["Opus", "Fable", "Sonnet", "Haiku"];

/// Lo último leído del modelo en la transcripción de una sesión.
#[derive(Default, Clone)]
struct ModelSeen {
    session_id: String,
    path: Option<PathBuf>,
    /// Hasta dónde se ha leído: el principio de la primera línea que aún no estaba entera.
    pos: u64,
    /// El modelo de la última respuesta (tal cual) y dónde empieza esa línea.
    last: Option<(String, u64)>,
    /// No se encontró la transcripción: no se vuelve a buscar hasta entonces.
    missing_until: Option<std::time::Instant>,
}

/// Cuánto se espera, por defecto, a volver a buscar una transcripción que no estaba.
const MODEL_MISSING_TTL: Duration = Duration::from_secs(30);

/// Pone al día el modelo de cada sesión de `targets` (id y su Claude) con lo nuevo de su
/// transcripción. E/S síncrona: en `spawn_blocking`. Devuelve si cambió alguno.
fn refresh_seen(
    seen: &std::sync::Mutex<std::collections::HashMap<String, ModelSeen>>,
    home: &std::path::Path,
    targets: Vec<(String, ClaudeLink)>,
    missing_ttl: Duration,
) -> bool {
    let mut changed = false;
    for (id, link) in targets {
        let old = {
            let mut all = seen.lock().expect("modelo visto");
            let e = all.entry(id.clone()).or_default();
            if e.session_id != link.session_id {
                *e = ModelSeen {
                    session_id: link.session_id.clone(),
                    ..Default::default()
                };
            }
            e.clone()
        };
        let mut e = old.clone();
        if e.path.as_ref().is_none_or(|p| !p.is_file()) {
            if e.missing_until
                .is_some_and(|t| std::time::Instant::now() < t)
            {
                continue;
            }
            let config = link
                .config_dir
                .clone()
                .unwrap_or_else(|| claude::default_config_dir(home));
            e = ModelSeen {
                session_id: e.session_id,
                ..Default::default()
            };
            match crate::transcript::find(&config, &link.session_id) {
                Some(p) => e.path = Some(p),
                None => e.missing_until = Some(std::time::Instant::now() + missing_ttl),
            }
        }
        if let Some(path) = e.path.clone() {
            let len = std::fs::metadata(&path).map_or(0, |m| m.len());
            // Más corta que lo leído: es otra (reescrita); otra vez desde el principio.
            if len < e.pos {
                e.pos = 0;
                e.last = None;
            }
            if e.pos == 0 && len > 0 {
                // La primera vez, desde el final hacia atrás (las hay de cientos de megas).
                e.last = crate::transcript::last_model(&path);
                e.pos = crate::transcript::whole_lines_end(&path, len);
            } else if len > e.pos {
                let (found, pos) = crate::transcript::models_since(&path, e.pos);
                if found.is_some() {
                    e.last = found;
                }
                e.pos = pos;
            }
        }
        changed |= e.last != old.last;
        let mut all = seen.lock().expect("modelo visto");
        // Si entretanto cambió de conversación, lo leído ya no vale.
        if all.get(&id).is_some_and(|x| x.session_id == e.session_id) {
            all.insert(id, e);
        }
    }
    changed
}

/// Un modelo puesto por nido: vale mientras Claude no conteste después (`at`: lo que medía la
/// transcripción al cambiarlo) en esa conversación y siga corriendo (es solo para esta sesión).
struct ModelChosen {
    session_id: String,
    model: String,
    at: u64,
}

fn load_models(path: &std::path::Path) -> Vec<String> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| DEFAULT_MODELS.map(str::to_owned).to_vec())
}

/// Una sesión recién arrancada y, si hay quien mire los arranques, su bandeja retenida.
type Launched = (String, Option<crate::inbox::Hold>);

/// Otra forma de llegar a los demás equipos del grupo (en vez del hub), para las pruebas: recibe
/// el miembro, el método y los parámetros, y devuelve lo que contestaría ese equipo.
pub type PeerLink = Box<
    dyn Fn(
            crate::group::Member,
            String,
            serde_json::Value,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = e2e::PeerResult> + Send>>
        + Send
        + Sync,
>;

impl e2e::Host for AppState {
    fn identity(&self) -> &e2e::Identity {
        &self.identity
    }
    fn pairing(&self) -> &e2e::Pairing {
        &self.pairing
    }
    fn phones(&self) -> &std::sync::Mutex<e2e::Phones> {
        &self.phones
    }
    fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.tunnel_addr.get().copied()
    }
    fn browser_addr(&self) -> Option<std::net::SocketAddr> {
        self.browser_addr.get().copied()
    }
    fn hub_info(&self) -> Option<(String, String)> {
        self.hub.pair_info()
    }
    fn account(&self) -> Option<serde_json::Value> {
        self.hub.status.borrow().account.clone()
    }
    fn group(&self) -> Option<&crate::group::Group> {
        Some(&self.group)
    }
    fn group_changed(&self) {
        self.group_dirty.notify_one();
    }
    fn device_replaced(&self, old: &e2e::Phone, now: e2e::Scope) {
        // Sus sesiones del hub iban a nombre del id viejo: con el nuevo ya no se podrían quitar.
        self.hub.unsession(&old.id);
        if old.scope == e2e::Scope::Browser {
            // Era un navegador: el de antes, de baja en el grupo y fuera si sigue conectado.
            self.browsers.kick(&old.id);
            if self.group.remove_browser(&old.id) {
                self.group_dirty.notify_one();
            }
            crate::browser::forget_tools(self, &old.id);
        } else if now == e2e::Scope::Browser {
            // Era un teléfono y ahora es un navegador: deja de ser dispositivo del grupo (con lo
            // que entraría por cualquier equipo), como al quitarlo.
            let (_, rotated) = self.group.remove_device_rotating(&old.key);
            said_rotated(rotated);
            self.rotate_if_given(&old.board_kids);
            self.group_dirty.notify_one();
        }
    }
    fn browser_paired(&self, phone: &e2e::Phone) {
        self.group
            .set_browser(&phone.id, &self.group.own_key, &phone.name);
        self.group_dirty.notify_one();
        // Al teléfono: que una extensión emparejada por una sesión no pase desapercibida.
        if let Some(st) = self.this() {
            let body = format!("{} en {}", phone.name, <Self as e2e::Host>::host_name(self));
            tokio::spawn(async move { st.paired_push("Navegador emparejado", &body).await });
        }
    }
    fn device_paired(&self, phone: &e2e::Phone) {
        // Que un teléfono o una web emparejados por una sesión no pasen desapercibidos: una
        // sesión no puede aprobarse a sí misma los secretos del navegador sin que se sepa.
        if let Some(st) = self.this() {
            let body = format!("{} en {}", phone.name, <Self as e2e::Host>::host_name(self));
            tokio::spawn(async move { st.paired_push("Dispositivo emparejado", &body).await });
        }
    }

    fn sync_group_now(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.sync_group())
    }
    fn peer_call<'a>(
        &'a self,
        member: &'a crate::group::Member,
        method: &'a str,
        params: serde_json::Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = e2e::PeerResult> + Send + 'a>> {
        Box::pin(crate::mcp_api::peer_call(self, member, method, params))
    }
    fn peer_replays(&self) -> Option<&e2e::PeerReplays> {
        Some(&self.peer_replays)
    }
    fn host_name(&self) -> String {
        if let Some(n) = std::env::var("NIDO_NAME")
            .ok()
            .filter(|n| !n.trim().is_empty())
        {
            return n.trim().to_owned();
        }
        // El del sistema (en macOS no hay /etc/hostname), sin el dominio (Mac.local, Mac.casa…).
        let name = crate::sys::hostname().unwrap_or_default().trim().to_owned();
        let name = name.split('.').next().unwrap_or_default().to_owned();
        if name.is_empty() { "nido".into() } else { name }
    }
}

/// Un cambio de una sesión que merece aviso.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum AlertKind {
    /// Espera tu respuesta (un permiso, un menú).
    Waiting,
    /// Terminó de trabajar.
    Finished,
    /// La sesión mandó una alerta (`alert`): sale al momento.
    Requested,
}

#[derive(Debug, Clone)]
struct Alert {
    session: String,
    kind: AlertKind,
}

/// Cuánto urge una alerta (`alert`), de menos a más. Va dentro del aviso cifrado (`urgency`, sin
/// el campo si es normal): la app calla las bajas siempre y deja sonar las urgentes aunque
/// esté en pausa. Lo demás («Te necesita», «Terminó», los envíos, los secretos) es normal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Urgency {
    /// Algo que solo informa: llega en silencio.
    Low,
    #[default]
    Normal,
    /// Una incidencia grave o algo que el usuario pidió así: suena aunque la app esté en pausa.
    Urgent,
}

impl Urgency {
    /// La urgencia de su nombre (`low`, `normal`, `urgent`); sin ella, normal. Con otra cosa, el
    /// error que se le da a quien la pidió.
    pub(crate) fn parse(name: Option<&str>) -> Result<Urgency, String> {
        match name {
            None | Some("normal") => Ok(Urgency::Normal),
            Some("low") => Ok(Urgency::Low),
            Some("urgent") => Ok(Urgency::Urgent),
            Some(other) => Err(format!(
                "urgencia no válida: «{other}» (low, normal o urgent)"
            )),
        }
    }

    /// Como [`Urgency::parse`], de lo que llegó en el JSON de la petición (`null` o vacía: sin
    /// ella). Se mira aquí y no al leer el JSON: así el error es un 400 que dice cuáles valen.
    pub(crate) fn of_json(v: Option<&serde_json::Value>) -> Result<Urgency, String> {
        match v {
            None | Some(serde_json::Value::Null) => Urgency::parse(None),
            Some(serde_json::Value::String(s)) if s.trim().is_empty() => Urgency::parse(None),
            Some(serde_json::Value::String(s)) => Urgency::parse(Some(s)),
            Some(other) => Urgency::parse(Some(&other.to_string())),
        }
    }
}

/// Antes de avisar se espera un poco: si en ese tiempo la ves (en la web, en la app) o sigue
/// sola, no hace falta.
const ALERT_DELAY: Duration = Duration::from_secs(6);
/// «Terminó» espera más: a menudo enseguida le llega algo (un subagente, otra sesión) y sigue.
const FINISHED_DELAY: Duration = Duration::from_secs(20);
/// Como mucho un push de alertas por sesión en este tiempo.
const ALERT_EVERY: Duration = Duration::from_secs(30);
/// Como mucho una alerta urgente por sesión en este tiempo (las de más van como normales).
const URGENT_EVERY: Duration = Duration::from_secs(60);
/// El texto de una alerta, como mucho (en caracteres).
const ALERT_MAX_CHARS: usize = 500;

/// Qué hacer con una alerta según el freno.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Offer {
    /// Sale ya (con las que esperaban).
    Now,
    /// Es la primera que espera: sale con las que se junten cuando pase este tiempo.
    Schedule(Duration),
    /// Ya hay otras esperando: sale con ellas.
    Joined,
}

/// Lo que se juntó de una sesión para el siguiente push: cuántas, la última y si todas eran
/// alertas.
#[derive(Debug, Clone, PartialEq)]
struct Held {
    count: usize,
    /// El tipo de la última (`None`: una alerta).
    kind: Option<NoteKind>,
    text: String,
    only_alerts: bool,
    /// La más alta de las que se juntaron.
    urgency: Urgency,
}

/// El freno de las notas que mandan las sesiones (alertas y envíos): cuándo salió el último push
/// de cada sesión y las que se juntaron mientras tanto. Las urgentes van aparte: cuándo salió
/// la última de cada sesión.
#[derive(Debug, Default)]
struct AlertThrottle {
    last: std::collections::HashMap<String, std::time::Instant>,
    held: std::collections::HashMap<String, Held>,
    urgent: std::collections::HashMap<String, std::time::Instant>,
}

impl AlertThrottle {
    /// Una nota nueva: se apunta y dice si sale ya, si hay que poner el reloj o si se junta.
    fn offer(
        &mut self,
        session: &str,
        kind: Option<NoteKind>,
        text: &str,
        urgency: Urgency,
        now: std::time::Instant,
    ) -> Offer {
        // Antes de mirar el freno: si sale ya, se lleva también las que esperaban, y si no,
        // `pending` dice si es la primera (la que pone el reloj).
        self.hold(session, kind, text, urgency);
        if self.allow(session, now) {
            Offer::Now
        } else if self.pending(session) == 1 {
            Offer::Schedule(self.remaining(session, now))
        } else {
            Offer::Joined
        }
    }

    /// Si una alerta urgente puede salir ahora, sin pasar por el freno (ni contar para él): como
    /// mucho una por `URGENT_EVERY`. Si puede, cuenta desde ahora.
    fn urgent(&mut self, session: &str, now: std::time::Instant) -> bool {
        if self
            .urgent
            .get(session)
            .is_some_and(|t| now.saturating_duration_since(*t) < URGENT_EVERY)
        {
            return false;
        }
        self.urgent.insert(session.to_owned(), now);
        true
    }

    /// La urgente que contó en `at` no salió (sin teléfonos, ya leída, el hub no la dio por
    /// enviada): su minuto no cuenta. Si entre tanto contó otra, se queda la de esa.
    fn spare_urgent(&mut self, session: &str, at: std::time::Instant) {
        if self.urgent.get(session) == Some(&at) {
            self.urgent.remove(session);
        }
    }

    /// Si puede salir un push ahora; si puede, cuenta desde ahora.
    fn allow(&mut self, session: &str, now: std::time::Instant) -> bool {
        if self
            .last
            .get(session)
            .is_some_and(|t| now.saturating_duration_since(*t) < ALERT_EVERY)
        {
            return false;
        }
        self.last.insert(session.to_owned(), now);
        true
    }

    /// Cuánto falta para que pueda salir el siguiente.
    fn remaining(&self, session: &str, now: std::time::Instant) -> Duration {
        self.last.get(session).map_or(Duration::ZERO, |t| {
            ALERT_EVERY.saturating_sub(now.saturating_duration_since(*t))
        })
    }

    /// Apunta una para el siguiente push.
    fn hold(&mut self, session: &str, kind: Option<NoteKind>, text: &str, urgency: Urgency) {
        let h = self.held.entry(session.to_owned()).or_insert(Held {
            count: 0,
            kind: None,
            text: String::new(),
            only_alerts: true,
            urgency,
        });
        h.count += 1;
        h.urgency = h.urgency.max(urgency);
        h.only_alerts &= kind.is_none();
        h.kind = kind;
        h.text = text.to_owned();
    }

    /// Cuántas hay juntas esperando.
    fn pending(&self, session: &str) -> usize {
        self.held.get(session).map_or(0, |h| h.count)
    }

    /// Las que se juntaron, y queda vacío.
    fn take(&mut self, session: &str) -> Option<Held> {
        self.held.remove(session)
    }

    /// Salió un push de la sesión por otro lado (el de un secreto): cuenta para el freno.
    fn stamp(&mut self, session: &str, now: std::time::Instant) {
        self.last.insert(session.to_owned(), now);
    }

    /// Pasó el tiempo de las que esperaban: `None` si salen ya (o ya no queda ninguna); si
    /// entre tanto salió otro push de la sesión (el de un secreto), lo que falta.
    fn due(&mut self, session: &str, now: std::time::Instant) -> Option<Duration> {
        if self.pending(session) == 0 || self.allow(session, now) {
            None
        } else {
            Some(self.remaining(session, now))
        }
    }
}

/// El título y el texto del push de lo que se juntó de una sesión: una alerta, «🔔 sesión
/// (equipo)» y su texto; un texto para copiar o un fichero, con 📋 o 📎 y su título; varias,
/// cuántas («N alertas: <la última>» o, si no todas eran alertas, «N envíos de <sesión>»).
fn push_text(name: &str, host: &str, h: &Held) -> (String, String) {
    let icon = match (h.count, h.kind) {
        (1, Some(NoteKind::Clipboard)) => "📋",
        (1, Some(NoteKind::File)) => "📎",
        _ => "🔔",
    };
    let body = match h.count {
        1 => h.text.clone(),
        n if h.only_alerts => format!("{n} alertas: {}", h.text),
        n => format!("{n} envíos de {name}"),
    };
    (format!("{icon} {name} ({host})"), body)
}

/// La clave de colapso de un aviso: agrupa en la pantalla de bloqueo los de la misma sesión (el
/// siguiente sustituye al anterior), sin decirle al hub cuál es. Una urgente lleva otra (el hash
/// de `session!`): así el siguiente aviso de la sesión no la sustituye.
fn collapse_key(session: &str, urgency: Urgency) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if urgency == Urgency::Urgent {
        format!("{session}!").hash(&mut h);
    } else {
        session.hash(&mut h);
    }
    format!("{:x}", h.finish())
}

/// El texto de una alerta, sin caracteres de control (salvo saltos de línea y tabuladores: ni
/// secuencias de escape, que pintarían en la terminal de `nido alerts`), sin espacios alrededor y
/// recortado. `None` si queda vacío.
pub(crate) fn alert_text(text: &str) -> Option<String> {
    let t = without_controls(text);
    let t: String = t.trim().chars().take(ALERT_MAX_CHARS).collect();
    let t = t.trim_end();
    (!t.is_empty()).then(|| t.to_owned())
}

/// `s` sin caracteres de control (C0, DEL y C1) menos `\n` y `\t`. Las secuencias de escape van
/// enteras: CSI (`ESC [ … final`), OSC (`ESC ] … BEL` o `ESC \`) y las de un carácter.
fn without_controls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\t' => out.push(c),
            '\u{1b}' => match chars.next() {
                // CSI: parámetros e intermedios hasta el final (@ a ~).
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC, DCS, SOS, PM, APC: hasta BEL o ST (`ESC \`).
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            },
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// La hora de parada que se guarda tras un escaneo (ms; 0: no se sabe). Se apunta al ver parada
/// una que estaba viva en el escaneo de antes (`was_alive`). En marcha se olvida: si luego se
/// para sin que nido lo vea, no se sabe desde cuándo, y la de antes ya no vale.
fn stop_time(stopped: u64, alive: bool, was_alive: bool, now: u64) -> u64 {
    if alive {
        0
    } else if was_alive {
        now
    } else {
        stopped
    }
}

/// Las alertas que el usuario aún no ha visto.
fn unread_alerts(alerts: &[AlertRec], seen: u64) -> Vec<AlertRec> {
    alerts.iter().filter(|a| a.at > seen).cloned().collect()
}

/// Lo que la web recibe por el WebSocket de eventos: las sesiones (en su orden) y el orden de
/// las carpetas.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Listing {
    pub sessions: Vec<SessionView>,
    pub folders: Vec<String>,
}

/// Lo que la web ve de una sesión.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionView {
    pub id: String,
    pub name: String,
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    pub autostart: bool,
    pub created: u64,
    /// Cuándo se paró (ms; 0: no se sabe). Solo vale si no está viva.
    #[serde(skip_serializing_if = "crate::registry::is_zero")]
    pub stopped: u64,
    pub alive: bool,
    pub claude: Option<ClaudeView>,
    pub folder: Option<String>,
    /// Terminó de trabajar y el usuario aún no la ha abierto.
    pub unread: bool,
    /// Quién la abrió con el MCP de nido (`equipo/id`); `None`: el usuario.
    pub opened_by: Option<String>,
    /// Las alertas que mandó y el usuario aún no ha visto.
    pub alerts: Vec<AlertRec>,
    /// Cuándo cambiaron por última vez sus envíos (ver `Outbox::rev`; 0: no desde que arrancó
    /// nido): si cambia, la web y la app vuelven a pedirlos.
    #[serde(skip_serializing_if = "crate::registry::is_zero")]
    pub items_rev: u64,
    /// El secreto que espera que le den (ver `secrets::Asks`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<crate::secrets::AskView>,
    /// El secreto para el navegador que espera que el usuario apruebe (ver
    /// `browser_secrets::Asks`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_secret: Option<crate::browser_secrets::AskView>,
    /// El resumen de su plan, si tiene (ver `plan::Summary`): si cambia su `rev`, la web y la app
    /// vuelven a pedirlo (`GET /api/v1/sessions/{id}/plan`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<crate::plan::Summary>,
    /// Lo que espera en su bandeja, aún sin entregar (ver `Inbox::count`): los mensajes de otras
    /// sesiones (`send` del MCP) y los avisos de nido (de las suscripciones y de `wait_quota`);
    /// falta si no hay. La web y la app lo enseñan con la sesión parada.
    #[serde(skip_serializing_if = "crate::registry::is_zero")]
    pub pending: u64,
    /// Una sesión de utebo/ia y su modelo (`{kind: "utebo", model}`); sin él, de Claude.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<crate::utebo::Provider>,
    /// Privilegiada (ver `Session::privileged`): sin permisos, y actúa sobre las demás.
    pub privileged: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClaudeView {
    /// Subagentes y órdenes en segundo plano (`agents`, `shells`, y desde cuándo: `since`, en ms).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<serde_json::Value>,
    pub session_id: String,
    /// Corriendo ahora (si no, es la última conversación conocida, para retomarla).
    pub running: bool,
    pub status: Option<String>,
    pub title: Option<String>,
    pub account: Option<String>,
    /// El modelo, para enseñarlo («Opus 5.5»): el de su última respuesta o el que le puso nido.
    pub model: Option<String>,
    /// Los modelos que se pueden elegir (`POST /api/v1/sessions/{id}/model`).
    pub models: Vec<String>,
    /// Sin arrancar aún, Claude pregunta si confía en la carpeta (eso lo contesta el usuario).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub trusting: bool,
}

impl AppState {
    pub fn new(
        paths: Paths,
        launcher: Launcher,
        token: Option<String>,
        loopback_only: bool,
    ) -> Result<Arc<Self>, RegistryError> {
        let registry = Registry::load(&paths.registry())?;
        let uploads = paths.state.join("uploads");
        let hub = hub::Hub::new(paths.config.join("hub.json"));
        let (alerts, alerts_rx) = tokio::sync::mpsc::unbounded_channel();
        let (launched, launched_rx) = tokio::sync::mpsc::unbounded_channel();
        let paths_config_pair = paths.config.join("pair-demo.json");
        let inbox = crate::inbox::Inbox::load(paths.state.join("inbox.json"));
        let subscriptions =
            crate::subscriptions::Subscriptions::load(paths.data.join("subscriptions.json"));
        let quota_waits = crate::quota_wait::QuotaWaits::load(&paths.data.join("quota_waits.json"));
        let identity = e2e::Identity::load_or_create(&paths.config.join("hub.key"))
            .map_err(|e| RegistryError::Io(std::io::Error::other(e)))?;
        let phones = e2e::Phones::load(paths.data.join("phones.json"));
        let pending_notices =
            crate::notices::Pending::load(paths.state.join("avisos-pendientes.json"));
        let group = crate::group::Group::load(paths.data.join("group.json"), identity.public);
        let board = crate::board::BoardCache::load(paths.data.join("board.json"), hub.clone());
        // El equipo que sale del grupo no se lleva el tablero (decisión 8 de los proyectos).
        {
            let board = board.clone();
            group.on_leave(move || board.clear());
        }
        // Los dispositivos emparejados antes de haber grupo, también en él.
        // Los navegadores no: se quedan en este equipo (ver `browser.rs`).
        for p in phones.list() {
            if p.scope.is_full()
                && !group.snapshot().devices.iter().any(|d| d.key == p.key)
                && let Ok(k) =
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &p.key)
            {
                group.add_device(&k, &p.name);
            }
        }
        // Un teléfono que se volvió a emparejar como navegador deja de ser dispositivo del grupo
        // (`device_replaced`). Si se cortó a medias (antes de darlo de baja, o con la clave aún en
        // `phones.json`, que `Phones::load` ya quita), se termina aquí, con la rotación de siempre.
        let stale: Vec<String> = {
            let devices = group.snapshot().devices;
            phones
                .list()
                .iter()
                .filter(|p| !p.scope.is_full())
                .filter(|p| devices.iter().any(|d| d.key == p.key && !d.removed))
                .map(|p| p.key.clone())
                .collect()
        };
        for key in stale {
            let (_, rotated) = group.remove_device_rotating(&key);
            said_rotated(rotated);
        }
        let accounts = accounts::Accounts::new(&paths.home, &paths.data);
        let secrets_dir = paths.state.join("secrets");
        let outbox = Arc::new(crate::outbox::Outbox::new(
            paths.state.join("outbox"),
            secrets_dir.clone(),
        ));
        let browser_secrets = crate::browser_secrets::Store::new(&secrets_dir);
        let secrets = Arc::new(crate::secrets::Store::new(secrets_dir));
        let utebo = Arc::new(crate::utebo::Utebo::new(
            &paths.state,
            crate::utebo::base_url(),
        ));
        let plans = Arc::new(crate::plan::Plans::new(paths.state.clone()));
        let voice_memory = Arc::new(crate::voice_memory::VoiceMemory::new(paths.state.clone()));
        let models = load_models(&paths.state.join("models.json"));
        Ok(Arc::new_cyclic(|this| Self {
            this: this.clone(),
            browsers: crate::browser::Browsers::load(paths.data.join("browser_tools.json")),
            paths,
            launcher,
            registry: Mutex::new(registry),
            token,
            loopback_only,
            uploads,
            views: watch::Sender::new(Listing::default()),
            refresh: Notify::new(),
            last_status: Default::default(),
            accounts,
            turns: Default::default(),
            mcp_cursors: Default::default(),
            answers: Default::default(),
            acts: Default::default(),
            inbox,
            background: Default::default(),
            finished_pushed: Default::default(),
            alert_throttle: Default::default(),
            hub,
            board,
            alerts,
            alerts_rx: std::sync::Mutex::new(Some(alerts_rx)),
            identity,
            pairing: e2e::Pairing::load(paths_config_pair),
            phones: std::sync::Mutex::new(phones),
            tunnel_addr: Default::default(),
            browser_addr: Default::default(),
            direct: Default::default(),
            group,
            board_rotation_owed: Default::default(),
            group_dirty: Notify::new(),
            peer_replays: Default::default(),
            mcp_marks: Default::default(),
            mcp_parents: Default::default(),
            subscriptions,
            quota_waits,
            quiet: Default::default(),
            peer_link: Default::default(),
            launched,
            launched_rx: std::sync::Mutex::new(Some(launched_rx)),
            trust_told: Default::default(),
            trusting: Default::default(),
            secrets,
            asks: Default::default(),
            browser_secrets,
            browser_asks: Default::default(),
            paired_pushes: Default::default(),
            pending_notices,
            outbox,
            plans,
            progress: Default::default(),
            voice_memory,
            utebo,
            models: std::sync::Mutex::new(models),
            model_seen: Default::default(),
            model_refreshing: Mutex::new(()),
            model_missing_ttl: std::sync::Mutex::new(MODEL_MISSING_TTL),
            model_chosen: Default::default(),
            search: Default::default(),
            searching: Default::default(),
            queues: Default::default(),
            stopping: Default::default(),
            stop_locks: Default::default(),
            launch_locks: Default::default(),
            launch_tokens: Default::default(),
            #[cfg(target_os = "linux")]
            daemon_moves: Default::default(),
        }))
    }

    /// Mira qué sesiones viven y qué Claude corre en cada una; guarda en el registro la
    /// conversación si cambió (p. ej. tras `/clear`) y publica la lista.
    pub async fn scan(&self) {
        let procfs = Procfs::default();
        let mut reg = self.registry.lock().await;
        let mut views = Vec::with_capacity(reg.sessions().len());
        let sessions: Vec<Session> = reg.sessions().to_vec();
        // Las que estaban vivas en el escaneo de antes: si ya no, se acaban de parar.
        let was_alive: std::collections::HashSet<String> = self
            .views
            .borrow()
            .sessions
            .iter()
            .filter(|v| v.alive)
            .map(|v| v.id.clone())
            .collect();
        let models = self.models();
        let utebo_models: Vec<String> = self
            .utebo
            .known_models()
            .into_iter()
            .map(|m| m.id)
            .collect();
        let mut alive_ids = Vec::new();
        // Las que acaban de parar con la cuenta por defecto: ¿fue por el límite?
        let mut limit_checks: Vec<ClaudeLink> = Vec::new();
        for s in sessions {
            let alive = launch::is_alive(&self.paths, &s.id);
            if alive {
                alive_ids.push(s.id.clone());
            }
            let stopped = stop_time(s.stopped, alive, was_alive.contains(&s.id), now_ms());
            if stopped != s.stopped {
                let _ = reg.update(&s.id, |x| x.stopped = stopped);
            }
            let holder = alive
                .then(|| launch::holder_pid(&self.paths, &s.id))
                .flatten()
                .and_then(|pid| u32::try_from(pid).ok());
            // Parándose con su conversación en un trabajo en segundo plano: el registro ya tiene
            // la del trabajo, y el Claude que se apaga no la cambia (ver `StopPin`). Se mira antes
            // de buscar su Claude, con el registro cogido: la marca no cambia entre medias.
            let pinned = self.pinned(&s.id, holder);
            let found = holder.and_then(|pid| claude::find_claude(&procfs, pid, &self.paths.home));
            let mut link = s.claude.clone();
            match &found {
                _ if pinned => {}
                Some(f) => link = Some(fresh_link(&s, f)),
                // Salió de Claude y sigue en la shell: al restaurar, solo la shell.
                None if alive && link.as_ref().is_some_and(|l| l.inside_shell) => link = None,
                None => {}
            }
            if link != s.claude {
                let _ = reg.update(&s.id, |x| x.claude = link.clone());
            }
            // Claude Code pasó su conversación a un trabajo en segundo plano: se sigue ahí (lo de
            // arriba), y los mensajes esperan a que vuelva (su `nido mcp` no le llega).
            let job = found.as_ref().and_then(|f| f.parked.as_ref());
            if self.inbox.parked(&s.id, job.is_some()) {
                match job {
                    Some(j) => eprintln!(
                        "nido: {}: Claude Code pasó la conversación al trabajo en segundo plano {} \
                         ({}); sin channel mientras siga ahí",
                        s.name, j.id, j.session_id
                    ),
                    None => eprintln!(
                        "nido: {}: la conversación ya no está en segundo plano",
                        s.name
                    ),
                }
            }
            // Ha terminado de trabajar (de «busy» a cualquier otro estado): queda «sin leer»
            // hasta que el usuario la abra.
            let status = found.as_ref().and_then(|f| f.info.status.clone());
            let prev = self
                .last_status
                .lock()
                .expect("estado")
                .insert(s.id.clone(), status.clone())
                .flatten();
            let mut finished = s.finished;
            if prev.as_deref() == Some("busy") && status.as_deref() != Some("busy") {
                // Ha parado: si fue por el límite de uso de la cuenta por defecto, se avisa a
                // las cuentas (con el cambio automático, pasa ya a otra). Solo al parar: así no
                // cuentan las que ya estaban paradas, ni las que siguen con el aviso tras un
                // cambio.
                if let Some(l) = link
                    .as_ref()
                    .filter(|l| s.provider.is_none() && default_account(l, &self.paths.home))
                {
                    limit_checks.push(l.clone());
                }
                finished = now_ms();
                let _ = reg.update(&s.id, |x| x.finished = finished);
                let kind = if status.as_deref() == Some("waiting") {
                    AlertKind::Waiting
                } else {
                    AlertKind::Finished
                };
                let _ = self.alerts.send(Alert {
                    session: s.id.clone(),
                    kind,
                });
            } else if status.as_deref() == Some("waiting") && prev.as_deref() != Some("waiting") {
                let _ = self.alerts.send(Alert {
                    session: s.id.clone(),
                    kind: AlertKind::Waiting,
                });
            }
            // Una de utebo/ia se ha quedado esperando: puede ser el aviso del clasificador del modo
            // auto.
            if alive
                && s.provider.is_some()
                && status.as_deref() == Some("waiting")
                && prev.as_deref() != Some("waiting")
            {
                self.watch_classifier_notice(&s.id, &s.name);
            }
            // La pregunta de una sesión que ya no vive se cierra: su Claude no puede recibir la
            // ruta.
            if !alive {
                self.asks.cancel_session(&s.id);
                self.browser_asks.cancel_session(&s.id);
            }
            views.push(SessionView {
                id: s.id.clone(),
                name: s.name.clone(),
                cwd: s.cwd.clone(),
                argv: s.argv.clone(),
                autostart: s.autostart,
                created: s.created,
                stopped,
                folder: s.folder.clone(),
                unread: finished > s.seen,
                opened_by: s.opened_by.clone(),
                alerts: unread_alerts(&s.alerts, s.seen),
                items_rev: self.outbox.rev(&s.id),
                secret: self.asks.view_for(&s.id),
                browser_secret: self.browser_asks.view_for(&s.id),
                plan: self.plans.summary(&s.id),
                pending: self.inbox.count(&s.id) as u64,
                provider: s.provider.clone(),
                privileged: self.paths.privileged(&s),
                alive,
                claude: link.map(|l| ClaudeView {
                    // Una de utebo/ia: el modelo que le puso nido, y los de utebo/ia.
                    model: match &s.provider {
                        Some(p) => Some(p.model().to_owned()),
                        None => self.model_of(&s.id, &l, found.is_some()),
                    },
                    models: match &s.provider {
                        Some(_) => utebo_models.clone(),
                        None => models.clone(),
                    },
                    background: found.as_ref().and_then(|_| {
                        self.background
                            .lock()
                            .expect("segundo plano")
                            .get(&s.id)
                            .cloned()
                    }),
                    trusting: found.is_none() && self.is_trusting(&s.id),
                    session_id: l.session_id,
                    running: found.is_some(),
                    status: found.as_ref().and_then(|f| f.info.status.clone()),
                    title: found.as_ref().and_then(|f| f.info.name.clone()),
                    account: l.account,
                }),
            });
        }
        let targets: Vec<(String, ClaudeLink)> = reg
            .sessions()
            .iter()
            .filter_map(|s| s.claude.clone().map(|l| (s.id.clone(), l)))
            .collect();
        let listing = Listing {
            sessions: views,
            folders: reg.folders().to_vec(),
        };
        // Publicada antes de soltar el registro: el siguiente escaneo lee de ella qué estaba vivo
        // (`was_alive`), y con la de antes apuntaría otra vez la misma parada.
        self.views.send_if_modified(|cur| {
            let changed = *cur != listing;
            if changed {
                *cur = listing;
            }
            changed
        });
        drop(reg);
        if !limit_checks.is_empty() && self.accounts.view().auto_switch {
            let accounts = self.accounts.clone();
            let home = self.paths.home.clone();
            tokio::spawn(report_limit(accounts, home, limit_checks));
        }
        self.adopt_daemons(alive_ids);
        self.refresh_models(targets).await;
    }

    /// Con systemd: el demonio de Claude Code que aparezca en una sesión viva (`alive`) se saca a
    /// su propia unidad en cuanto se ve (ver `launch::move_daemon_out`): así sobrevive a que se
    /// pare la sesión o se salga de su Claude, y no cuenta para su límite de memoria. Fuera del
    /// hilo y de uno en uno; si no se puede, se vuelve a probar cada vez más espaciado.
    fn adopt_daemons(&self, alive: Vec<String>) {
        #[cfg(target_os = "linux")]
        if self.launcher == launch::Launcher::Systemd {
            let (paths, moves) = (self.paths.clone(), self.daemon_moves.clone());
            tokio::task::spawn_blocking(move || {
                // Otro escaneo ya está en ello.
                let Ok(mut moves) = moves.try_lock() else {
                    return;
                };
                let now = std::time::Instant::now();
                let mut seen = Vec::new();
                for id in alive {
                    let Some(daemon) = launch::daemon_in_unit(&paths, &id) else {
                        continue;
                    };
                    seen.push(daemon);
                    if !moves.due(daemon, now) {
                        continue;
                    }
                    match launch::move_daemon_out(&paths, &id) {
                        Ok(n) => eprintln!(
                            "nido: {id}: el demonio de Claude Code ({n} procesos) sale de la \
                             sesión a su propia unidad"
                        ),
                        Err(e) => {
                            let wait = moves.failed(daemon, now);
                            eprintln!(
                                "nido: {id}: no se pudo sacar de la sesión el demonio de Claude \
                                 Code ({e}); se vuelve a probar en {} s",
                                wait.as_secs()
                            );
                        }
                    }
                }
                moves.forget_except(&seen);
            });
        }
        #[cfg(not(target_os = "linux"))]
        let _ = alive;
    }

    /// Al arrancar el equipo: vuelve a abrir las sesiones con autoarranque que no estén vivas.
    /// Solo una vez por arranque del equipo: si se reinicia nido (una actualización), las que
    /// estén paradas se quedan paradas.
    pub async fn restore(&self) {
        let marker = self.paths.state.join("restored-boot");
        let boot = crate::sys::boot_id();
        if let (Some(b), Ok(seen)) = (&boot, std::fs::read_to_string(&marker))
            && crate::sys::same_boot(b, seen.trim())
        {
            return;
        }
        if let Some(b) = &boot {
            let _ = std::fs::create_dir_all(&self.paths.state);
            if let Err(e) = std::fs::write(&marker, b) {
                eprintln!("nido: no se pudo apuntar el arranque restaurado: {e}");
            }
        }
        let sessions: Vec<Session> = self.registry.lock().await.sessions().to_vec();
        for s in sessions.iter().filter(|s| s.autostart) {
            // Como al arrancarla a mano (`start_session`): no a la vez que otro arranque.
            let _one = self.launch_lock(&s.id).await;
            if !launch::is_alive(&self.paths, &s.id) {
                if let Err(e) = stop_running_job(self, &s.id).await {
                    eprintln!("nido: no se restaura {}: {e}", s.name);
                    continue;
                }
                let hold = self.launching(&s.id);
                match launch::start(&self.paths, self.launcher, &s.id, None) {
                    Ok(()) => self.launched(&s.id, hold),
                    Err(e) => eprintln!("nido: no se pudo restaurar {}: {e}", s.name),
                }
            }
        }
    }

    /// El turno para teclear en la sesión `id` (contestar un menú, cambiar el modo o el modelo,
    /// aceptar un aviso): de uno en uno en cada sesión, y sin esperar a las demás (una secuencia
    /// puede durar decenas de segundos).
    pub(crate) async fn turn(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let one = {
            let mut all = self.turns.lock().expect("turnos");
            // Los que no tiene nadie, fuera (si no, uno por cada sesión que haya existido).
            all.retain(|_, m| Arc::strong_count(m) > 1);
            all.entry(id.to_owned()).or_default().clone()
        };
        one.lock_owned().await
    }

    /// El candado para arrancar o reiniciar la sesión `id`: dos a la vez (un doble clic, la web y
    /// la app) lanzarían dos guardianes, y el que pierde diría que no arrancó una sesión que sí
    /// está en marcha. El segundo espera al primero y ya la encuentra viva.
    pub(crate) async fn launch_lock(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let one = {
            let mut all = self.launch_locks.lock().expect("arranques");
            all.retain(|_, m| Arc::strong_count(m) > 1);
            all.entry(id.to_owned()).or_default().clone()
        };
        one.lock_owned().await
    }

    /// Se va a arrancar la sesión `id`: su bandeja, retenida ya, antes de que su `nido mcp`
    /// pueda recoger (ver `Inbox::hold`), si alguien va a mirar su arranque
    /// (`spawn_startup_watch`) y a soltarla. Se le pasa a `launched`; si no arranca, se tira.
    pub(crate) fn launching(&self, id: &str) -> Option<crate::inbox::Hold> {
        let watched = self.launched_rx.lock().expect("arranques").is_none();
        watched.then(|| self.inbox.hold(id))
    }

    /// Se acaba de arrancar la sesión `id` (con lo que dio `launching`): si es un Claude con el
    /// channel de nido, que se mire su pantalla de arranque.
    pub(crate) fn launched(&self, id: &str, hold: Option<crate::inbox::Hold>) {
        // Lo que se sabía de su channel (rechazo, su Claude, parada) era del arranque anterior.
        self.inbox.relaunched(id);
        self.trust_told.lock().expect("confianza").remove(id);
        self.set_trusting(id, false);
        let _ = self.launched.send((id.to_owned(), hold));
    }
}

impl AppState {
    /// ¿Está fijada la conversación de `id` mientras se para (ver `StopPin`)? Con su guardián de
    /// ahora (`holder`): si ya no es el de la parada, o la parada se dejó, la marca se quita.
    /// Se llama con el registro cogido.
    fn pinned(&self, id: &str, holder: Option<u32>) -> bool {
        let mut stopping = self.stopping.lock().expect("parando");
        match stopping.get(id) {
            None => false,
            Some(p) if !p.released && holder == Some(p.holder) => true,
            Some(_) => {
                stopping.remove(id);
                false
            }
        }
    }

    /// ¿Se está parando `id` con su conversación fijada (ver `StopPin`)?
    pub fn stopping(&self, id: &str) -> bool {
        self.stopping
            .lock()
            .expect("parando")
            .get(id)
            .is_some_and(|p| !p.released)
    }

    /// Los modelos que se pueden elegir (ver `models`).
    pub fn models(&self) -> Vec<String> {
        self.models.lock().expect("modelos").clone()
    }

    /// Lo que enseñó el menú de `/model`: se guarda si cambió.
    /// Lo que hay en la cola de Claude según la transcripción `path` (sin los avisos del
    /// sistema), y hasta dónde está leída. Lee solo lo nuevo desde la vez anterior; bloquea.
    fn queue_of(&self, path: &std::path::Path) -> (Vec<String>, u64) {
        let mut queues = self.queues.lock().expect("colas");
        let q = queues.entry(path.to_owned()).or_default();
        if q.read(path).is_err() {
            *q = Default::default();
        }
        (q.shown(), q.offset())
    }

    fn remember_models(&self, models: Vec<String>) {
        let mut cur = self.models.lock().expect("modelos");
        if *cur == models || models.is_empty() {
            return;
        }
        *cur = models;
        let path = self.paths.state.join("models.json");
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(&path, serde_json::to_vec(&*cur).unwrap_or_default()) {
            eprintln!("nido: no se pudieron guardar los modelos: {e}");
        }
    }

    /// Para las pruebas: cuánto se tarda en volver a buscar una transcripción que no estaba.
    pub fn set_model_missing_ttl(&self, ttl: Duration) {
        *self.model_missing_ttl.lock().expect("ttl") = ttl;
    }

    /// Pone al día el modelo de las sesiones `targets` con lo nuevo de sus transcripciones, en
    /// un hilo aparte (fuera del cerrojo del registro y del de tokio); si alguno cambió, que se
    /// vuelva a escanear. De uno en uno: si ya hay otro, nada.
    async fn refresh_models(&self, targets: Vec<(String, ClaudeLink)>) {
        let Ok(_one) = self.model_refreshing.try_lock() else {
            return;
        };
        let (seen, home) = (self.model_seen.clone(), self.paths.home.clone());
        let ttl = *self.model_missing_ttl.lock().expect("ttl");
        let changed = tokio::task::spawn_blocking(move || refresh_seen(&seen, &home, targets, ttl))
            .await
            .unwrap_or(false);
        if changed {
            self.refresh.notify_one();
        }
    }

    /// La sesión de utebo/ia `id` (`name`) acaba de quedarse esperando, o se ha visto en su
    /// pantalla el aviso del clasificador del modo auto (`prompt::classifier_notice`): si está, se
    /// quita. Se mira unos segundos: la pantalla puede llegar después que el estado. Una a la vez
    /// por sesión.
    fn watch_classifier_notice(&self, id: &str, name: &str) {
        static WATCHING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
            std::sync::LazyLock::new(Default::default);
        struct Watching(String);
        impl Drop for Watching {
            fn drop(&mut self) {
                WATCHING.lock().expect("aviso").remove(&self.0);
            }
        }
        let Some(st) = self.this.upgrade() else {
            return;
        };
        if !WATCHING.lock().expect("aviso").insert(id.to_owned()) {
            return;
        }
        let watching = Watching(id.to_owned());
        let (id, name) = (id.to_owned(), name.to_owned());
        tokio::spawn(async move {
            let _watching = watching;
            let hello = Hello {
                role: Role::Viewer,
                cols: 80,
                rows: 24,
            };
            let Ok(stream) = holder_connect(&st, &id, hello).await else {
                return;
            };
            let (rd, wr) = crate::ipc::split(stream);
            let mut scr = prompt::Screen::new(rd, wr);
            for _ in 0..10 {
                let Ok(text) = scr.screen().await else {
                    return;
                };
                if prompt::classifier_notice(&text) {
                    dismiss_classifier_notice(&st, &id, &name, &mut scr).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
    }

    /// El modelo de la sesión `id` para enseñarlo: el que le puso nido, si Claude no ha
    /// contestado después; si no, el de su última respuesta (lo último que leyó
    /// `refresh_models`; aquí no se lee nada).
    fn model_of(&self, id: &str, link: &ClaudeLink, running: bool) -> Option<String> {
        let last = self
            .model_seen
            .lock()
            .expect("modelo visto")
            .get(id)
            .filter(|e| e.session_id == link.session_id)
            .and_then(|e| e.last.clone());
        let mut chosen = self.model_chosen.lock().expect("modelo elegido");
        if let Some(c) = chosen.get(id) {
            let answered = last.as_ref().is_some_and(|(_, at)| *at >= c.at);
            if running && c.session_id == link.session_id && !answered {
                return Some(c.model.clone());
            }
            chosen.remove(id);
        }
        last.map(|(m, _)| crate::transcript::model_name(&m))
    }
}

/// Al arrancar `nido serve`, con el MCP encendido: que Claude tenga `nido mcp` en su
/// configuración de usuario, en `~/.claude` y en cada perfil (`CLAUDE_CONFIG_DIR`) que usen las
/// sesiones (ver `claude::ensure_mcp_registered`). Sin `claude` en este equipo, nada. Los fallos
/// se dicen una vez y no paran nada.
pub async fn register_mcp(st: Arc<AppState>) {
    if !launch::mcp_on(&st.paths) {
        return;
    }
    if !registers_mcp(
        std::env::var_os("NIDO_HOME"),
        std::env::var("NIDO_REGISTER_MCP").ok(),
    ) {
        eprintln!(
            "nido: con NIDO_HOME no se registra el MCP de nido en Claude (NIDO_REGISTER_MCP=1 para hacerlo)"
        );
        return;
    }
    let mut dirs = {
        let reg = st.registry.lock().await;
        claude::config_dirs(
            reg.sessions().iter().filter_map(|s| s.claude.as_ref()),
            &st.paths.home,
        )
    };
    // La de utebo/ia, si ya hay clave (aunque aún no haya sesiones con ella), con su cerrojo:
    // crear o arrancar una sesión de utebo/ia no la registra a la vez.
    let utebo = Some(crate::utebo::config_dir(&st.paths.home));
    if st.utebo.has_key() && !dirs.contains(&utebo) {
        dirs.push(utebo.clone());
    }
    let mut utebo_done = if dirs.contains(&utebo) {
        Some(st.utebo.mcp_registered.lock().await)
    } else {
        None
    };
    let ok = register_mcp_in(&st, dirs).await;
    if let Some(done) = utebo_done.as_mut() {
        **done = ok.contains(&utebo);
    }
}

/// La configuración de Claude de las sesiones de utebo/ia (`~/.claude-ia`), con el MCP de nido
/// (su channel lo necesita registrado allí), en segundo plano: hasta que salga bien, una vez por
/// arranque de nido (ver `register_mcp`), y de una en una.
pub(crate) fn register_utebo_mcp(st: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if !launch::mcp_on(&st.paths)
            || !registers_mcp(
                std::env::var_os("NIDO_HOME"),
                std::env::var("NIDO_REGISTER_MCP").ok(),
            )
        {
            return;
        }
        let mut done = st.utebo.mcp_registered.lock().await;
        if *done {
            return;
        }
        let dir = Some(crate::utebo::config_dir(&st.paths.home));
        *done = register_mcp_in(&st, vec![dir.clone()]).await.contains(&dir);
    })
}

/// Lo que esperan crear o arrancar una sesión de utebo/ia a que se registre el MCP de nido en
/// `~/.claude-ia`: si tarda más, sigue en segundo plano y la sesión arranca igual (sin channel
/// si aún no está).
const UTEBO_MCP_WAIT: Duration = Duration::from_secs(3);

async fn wait_utebo_mcp(st: &Arc<AppState>) {
    let _ = tokio::time::timeout(UTEBO_MCP_WAIT, register_utebo_mcp(st.clone())).await;
}

/// Registra `nido mcp` en estas configuraciones de Claude, y dice cómo fue. Devuelve en cuáles
/// está (ya estaba, se ha puesto, o hay otro de otro ámbito que no se toca).
async fn register_mcp_in(st: &AppState, dirs: Vec<Option<PathBuf>>) -> Vec<Option<PathBuf>> {
    let path = std::env::var_os("PATH");
    let Some(program) = claude::find_program(path.as_deref(), &st.paths.home) else {
        eprintln!("nido: no encuentro claude: el MCP de nido no se registra");
        return Vec::new();
    };
    let nido = match launch::nido_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("nido: no se pudo registrar el MCP en Claude: sin la ruta de nido ({e})");
            return Vec::new();
        }
    };
    // En una carpeta neutra: el `.mcp.json` de donde se arrancó nido no cuenta.
    let neutral = st.paths.state.clone();
    let _ = std::fs::create_dir_all(&neutral);
    let cli = claude::Program {
        path: program,
        home: None,
        cwd: Some(neutral),
        timeout: None,
    };
    let done =
        tokio::task::spawn_blocking(move || claude::ensure_mcp_registered(&cli, &nido, &dirs))
            .await
            .unwrap_or_default();
    let mut ok = Vec::new();
    for (dir, r) in done {
        let profile = dir
            .as_ref()
            .map_or_else(|| "~/.claude".to_owned(), |d| d.display().to_string());
        if !matches!(r, claude::Registration::Failed(_)) {
            ok.push(dir);
        }
        match r {
            claude::Registration::Already => {}
            claude::Registration::Added => {
                eprintln!("nido: MCP de nido registrado en Claude ({profile})")
            }
            claude::Registration::Replaced => {
                eprintln!(
                    "nido: MCP de nido registrado de nuevo en Claude ({profile}): apuntaba a otro nido"
                )
            }
            claude::Registration::OtherScope(scope) => {
                eprintln!(
                    "nido: Claude ya tiene un MCP «nido» de otro ámbito ({profile}: {scope}); no se toca"
                )
            }
            claude::Registration::Failed(e) => {
                eprintln!("nido: no se pudo registrar el MCP de nido en Claude ({profile}): {e}")
            }
        }
    }
    ok
}

/// ¿Registra este nido su MCP en Claude? No si es uno de pruebas o de demostración (con
/// `NIDO_HOME`): el Claude es el de verdad del usuario, y lo dejaría apuntando a ese nido. Con
/// `NIDO_REGISTER_MCP=1`, sí.
fn registers_mcp(nido_home: Option<std::ffi::OsString>, flag: Option<String>) -> bool {
    nido_home.is_none() || flag.as_deref() == Some("1")
}

/// Cómo acabó la espera al registro del MCP antes de restaurar las sesiones.
#[derive(Debug, PartialEq, Eq)]
pub enum Registered {
    /// Antes del aviso.
    InTime,
    /// Tardó más que el aviso, pero acabó antes del tope.
    Late,
    /// Ni con el tope: se sigue sin él (cuando acabe, aún dice cómo fue).
    GaveUp,
}

/// Espera a que acabe de verdad el registro (`done`, cuando termina su tarea): si pasa de `warn`
/// se dice y se sigue esperando, hasta `cap` en total.
pub async fn registration_done(
    done: impl std::future::Future<Output = ()>,
    warn: Duration,
    cap: Duration,
) -> Registered {
    tokio::pin!(done);
    if tokio::time::timeout(warn, &mut done).await.is_ok() {
        return Registered::InTime;
    }
    eprintln!(
        "nido: registrar el MCP en Claude tarda más de {} s; se espera hasta {} s",
        warn.as_secs(),
        cap.as_secs()
    );
    match tokio::time::timeout(cap.saturating_sub(warn), done).await {
        Ok(()) => Registered::Late,
        Err(_) => Registered::GaveUp,
    }
}

/// Cuánto tiene que estar la caja de Claude en pantalla para dar por pintado su saludo.
const REPL_SETTLE: Duration = Duration::from_secs(1);

/// Cuánto se mira la pantalla de un Claude recién lanzado con el channel de nido.
pub const STARTUP_WINDOW: Duration = Duration::from_secs(60);
/// Lo más que se alarga mientras el usuario contesta si confía en la carpeta: este número de
/// plazos (con el de 60 s, 5 minutos).
const STARTUP_CAP: u32 = 5;

/// Mira la pantalla de cada Claude que se lanza con el channel de nido (ver `watch_startup`).
pub fn spawn_startup_watch(state: Arc<AppState>) {
    let Some(mut rx) = state.launched_rx.lock().expect("arranques").take() else {
        return;
    };
    tokio::spawn(async move {
        // Sin channel (o ya borrada), su bandeja se suelta al tirar `hold`.
        while let Some((id, hold)) = rx.recv().await {
            let Some(s) = state.registry.lock().await.get(&id).cloned() else {
                continue;
            };
            // Fuera del runtime: puede preguntarle a Claude su versión (`claude --version`, ver
            // `claude::channels_supported`).
            let (channel, old) = {
                let (paths, s) = (state.paths.clone(), s.clone());
                tokio::task::spawn_blocking(move || {
                    // Una que no arranca (utebo/ia sin clave) no tiene channel.
                    let channel =
                        launch::holder_config(&paths, &s, 80, 24).is_ok_and(|c| c.channel);
                    let old = !channel
                        && launch::channel_launch(&paths, &s.argv)
                            == launch::ChannelLaunch::OldClaude;
                    (channel, old)
                })
                .await
                .unwrap_or((false, false))
            };
            if !channel {
                // Con un Claude Code de antes de los channels: sin channel, y que se sepa.
                if old {
                    state.inbox.refuse(&id, crate::inbox::Refusal::OldClaude);
                }
                // Sin channel no hay arranque que mirar; pero una hija de `open` puede quedarse
                // en la pregunta de confiar en la carpeta, y eso es del usuario.
                if s.opened_by.is_some() && claude::is_claude(&s.argv) {
                    let st = state.clone();
                    tokio::spawn(async move { watch_trust(&st, &id).await });
                }
                continue;
            }
            let st = state.clone();
            let hold = hold.unwrap_or_else(|| st.inbox.hold(&id));
            tokio::spawn(async move { watch_held(&st, &id, STARTUP_WINDOW, hold).await });
        }
    });
}

/// La pantalla de arranque de un Claude lanzado con el channel de nido, como visor y durante
/// `window`. El aviso de los channels de desarrollo se acepta (un Enter) solo si lista
/// exactamente `server:nido`; con otra lista no se toca. Si Claude dice que no tiene el servidor
/// `nido`, o que la organización de su cuenta no permite channels, la sesión queda sin channel.
/// Lo demás (la pregunta de confiar en la carpeta) es del
/// usuario: se sigue mirando, y cuando se va el plazo vuelve a empezar (como mucho
/// `STARTUP_CAP` plazos en total). Devuelve en qué quedó: `Accept` si se aceptó, `Nothing` si no salió
/// nada (o se cerró la sesión).
pub async fn watch_startup(st: &Arc<AppState>, id: &str, window: Duration) -> prompt::Startup {
    watch_held(st, id, window, st.inbox.hold(id)).await
}

/// Lo lleva quien mira un arranque: dice si la sesión tiene en pantalla la pregunta de confiar en
/// la carpeta (ver `AppState::set_trusting`) y, al irse (por lo que sea), lo quita: sin nadie
/// mirando no se sabe si sigue, y mejor que la lista diga «arrancando» que una pregunta que quizá
/// ya no está. Si sigue mirando `keep_held`, se le pasa (así la lista no parpadea).
struct Trusting {
    st: Arc<AppState>,
    id: String,
}

impl Trusting {
    fn new(st: &Arc<AppState>, id: &str) -> Self {
        Self {
            st: st.clone(),
            id: id.to_owned(),
        }
    }

    fn set(&self, on: bool) {
        self.st.set_trusting(&self.id, on);
    }
}

impl Drop for Trusting {
    fn drop(&mut self) {
        self.st.set_trusting(&self.id, false);
    }
}

/// La pantalla de arranque de un Claude sin channel abierto con `open`, como visor: si sale la
/// pregunta de confiar en la carpeta, se avisa al usuario (`AppState::trust_waiting`). Hasta ver
/// a Claude esperando peticiones, que se cierre, o `STARTUP_WINDOW` por `STARTUP_CAP`.
async fn watch_trust(st: &Arc<AppState>, id: &str) {
    let trusting = Trusting::new(st, id);
    let mut seen = false;
    let until = tokio::time::Instant::now() + STARTUP_WINDOW * STARTUP_CAP;
    let mut scr: Option<HolderScreen> = None;
    while tokio::time::Instant::now() < until {
        if scr.is_none() {
            let hello = Hello {
                role: Role::Viewer,
                cols: 80,
                rows: 24,
            };
            match holder_connect(st, id, hello).await {
                Ok(stream) => {
                    let (rd, wr) = crate::ipc::split(stream);
                    scr = Some(prompt::Screen::new(rd, wr));
                }
                Err(_) if !launch::is_alive(&st.paths, id) => return,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            }
        }
        let Some(s) = scr.as_mut() else { return };
        match s.look().await {
            // Se sigue mirando hasta que se vaya: mientras, la lista lo dice.
            Ok(text) if prompt::trust_screen(&text) => {
                if !seen {
                    st.trust_waiting(id).await;
                }
                seen = true;
                trusting.set(true);
            }
            Ok(text) if prompt::repl(&text) => return,
            Ok(_) if seen => return,
            Ok(_) => {}
            Err(prompt::Unread::Slow) => scr = None,
            Err(prompt::Unread::Closed) => return,
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// `watch_startup`, con la bandeja ya retenida (`hold`, ver `AppState::launching`).
async fn watch_held(
    st: &Arc<AppState>,
    id: &str,
    window: Duration,
    hold: crate::inbox::Hold,
) -> prompt::Startup {
    use prompt::Startup;
    let started = tokio::time::Instant::now();
    let mut deadline = started + window;
    // La pregunta de confiar en la carpeta alarga el plazo, hasta este tope.
    let cap = started + window * STARTUP_CAP;
    let mut was_trust = false;
    let mut trusting = Some(Trusting::new(st, id));
    let (name, utebo) = st.registry.lock().await.get(id).map_or_else(
        || (id.to_owned(), false),
        |s| (s.name.clone(), s.provider.is_some()),
    );
    let mut scr: Option<HolderScreen> = None;
    let mut accepted = false;
    // Hasta ver a Claude ya esperando peticiones sin que diga que no tiene channel (con el aviso
    // aceptado), su bandeja no da nada (ver `Inbox::hold`).
    let mut hold = Some(hold);
    let mut repl_since: Option<tokio::time::Instant> = None;
    // El guardián de este arranque (ver `launch::HolderId`), desde que se conecta: si se
    // reinicia, lo de este arranque ya no vale para el nuevo.
    let mut holder: Option<launch::HolderId> = None;
    while tokio::time::Instant::now() < deadline {
        if scr.is_none() {
            if holder.is_some() && launch::holder_id(&st.paths, id) != holder {
                return Startup::Nothing;
            }
            let hello = Hello {
                role: Role::Viewer,
                cols: 80,
                rows: 24,
            };
            match holder_connect(st, id, hello).await {
                Ok(stream) => {
                    let (rd, wr) = crate::ipc::split(stream);
                    scr = Some(prompt::Screen::new(rd, wr));
                    // Escribe su pid antes de atender.
                    holder = holder.or_else(|| launch::holder_id(&st.paths, id));
                }
                // Aún no atiende (al restaurar no se espera a que arranque).
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            }
        }
        let Some(s) = scr.as_mut() else { break };
        let text = match s.look().await {
            Ok(t) => t,
            // Tarda: otra conexión, y se vuelve a mirar.
            Err(prompt::Unread::Slow) => {
                scr = None;
                continue;
            }
            Err(prompt::Unread::Closed) => break,
        };
        // Mientras está, y al irse, el plazo empieza de nuevo.
        let trust = prompt::trust_screen(&text);
        if let Some(t) = &trusting {
            t.set(trust);
        }
        if trust && !was_trust {
            st.trust_waiting(id).await;
        }
        if trust || was_trust {
            deadline = (tokio::time::Instant::now() + window)
                .min(cap)
                .max(deadline);
        }
        was_trust = trust;
        if utebo && prompt::classifier_notice(&text) {
            dismiss_classifier_notice(st, id, &name, s).await;
            continue;
        }
        match prompt::startup(&text) {
            Startup::Accept if !accepted => {
                // De uno en uno, y mirando otra vez ya con el turno: otro que mire la misma
                // sesión puede haberlo aceptado entretanto.
                let _one = st.turn(id).await;
                let Ok(text) = s.screen().await else {
                    break;
                };
                if prompt::startup(&text) == Startup::Accept {
                    if s.keys(b"\r").await.is_err() {
                        break;
                    }
                    eprintln!("nido: {name}: aceptado el aviso del channel de nido");
                    // Con el turno hasta que se vaya el aviso: así nadie lo ve aún y pulsa otra vez.
                    let gone = tokio::time::Instant::now() + Duration::from_secs(3);
                    while tokio::time::Instant::now() < gone {
                        match s.screen().await {
                            Ok(t) if prompt::startup(&t) == Startup::Accept => {
                                tokio::time::sleep(Duration::from_millis(100)).await
                            }
                            _ => break,
                        }
                    }
                }
                accepted = true;
            }
            Startup::Foreign(list) => {
                eprintln!(
                    "nido: {name}: el aviso de channels lista otros ({}); no se toca",
                    list.join(" ")
                );
                // Retenida hasta que el usuario lo conteste (ver `keep_held`).
                if let Some(h) = hold.take() {
                    tokio::spawn(keep_held(
                        st.paths.clone(),
                        holder,
                        scr.take(),
                        h,
                        name.clone(),
                        id.to_owned(),
                        trusting.take(),
                    ));
                }
                return Startup::Foreign(list);
            }
            r @ (Startup::NoServer | Startup::Blocked) => {
                let why = refusal_of(&r);
                st.inbox.refuse(id, why);
                log_refusal(why, &name, id);
                return r;
            }
            _ => {}
        }
        if hold.is_some() {
            match ready(s, &text, &mut repl_since).await {
                Ready::Wait => {}
                // Se sigue mirando hasta el plazo.
                Ready::Release => hold = None,
                // Retenida aún; con otra conexión, se vuelve a mirar.
                Ready::Reconnect => scr = None,
                Ready::Refuse(r) => {
                    let why = refusal_of(&r);
                    st.inbox.refuse(id, why);
                    log_refusal(why, &name, id);
                    return r;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // Se acabó el plazo sin haberla soltado: con el aviso o la pregunta en pantalla, en otra
    // (iniciar sesión, aprobar un MCP…), o sin que su guardián contestara. Claude podría tirar lo
    // que le llegue: retenida, y se sigue mirando (ver `keep_held`).
    if let Some(h) = hold.take() {
        tokio::spawn(keep_held(
            st.paths.clone(),
            holder,
            scr.take(),
            h,
            name,
            id.to_owned(),
            trusting.take(),
        ));
    }
    if accepted {
        Startup::Accept
    } else {
        Startup::Nothing
    }
}

type HolderScreen = prompt::Screen<crate::ipc::ReadHalf, crate::ipc::WriteHalf>;

/// Quita el aviso del clasificador del modo auto de la pantalla de `id` (`scr`), con su turno:
/// es de Claude Code, no una pregunta para el usuario.
async fn dismiss_classifier_notice(st: &AppState, id: &str, name: &str, scr: &mut HolderScreen) {
    let _one = st.turn(id).await;
    match prompt::dismiss_classifier_notice(scr).await {
        Ok(0) => {}
        Ok(_) => eprintln!("nido: {name}: quitado el aviso del clasificador del modo auto"),
        Err(e) => eprintln!("nido: {name}: no se pudo quitar el aviso del clasificador: {e}"),
    }
}

/// Cada cuánto mira `keep_held` (`elapsed`: desde que empezó): cada segundo el primer minuto, y
/// luego cada cinco (al restaurar puede haber muchas retenidas).
fn keep_pace(elapsed: Duration) -> Duration {
    if elapsed < Duration::from_secs(60) {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(5)
    }
}

/// Cada cuánto mira `keep_held` si sigue el Claude de la sesión: recorrer los procesos cuesta
/// (más en Windows), y al restaurar puede haber muchas retenidas.
const CLAUDE_EVERY: Duration = Duration::from_secs(5);

/// Si sigue el Claude de una sesión, con su guardián de este arranque.
#[derive(Debug, PartialEq, Eq)]
enum Present {
    Claude,
    NoClaude,
    /// Ya no está ese guardián: se cerró o se reinició la sesión.
    Replaced,
    /// No se pudo mirar.
    Unknown,
}

/// ¿Sigue habiendo un Claude (ver `claude::session_claude`) con `holder`, el guardián de la
/// sesión `id` en este arranque?
async fn claude_with(paths: &Paths, id: &str, holder: launch::HolderId) -> Present {
    let paths = paths.clone();
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || {
        let found = u32::try_from(holder.0)
            .is_ok_and(|h| claude::session_claude(&Procfs::default(), h, &paths.home).is_some());
        // Después de mirar: si entretanto se reinició, lo visto no vale para el nuevo.
        if launch::holder_id(&paths, &id) != Some(holder) || !launch::is_alive(&paths, &id) {
            Present::Replaced
        } else if found {
            Present::Claude
        } else {
            Present::NoClaude
        }
    })
    .await
    .unwrap_or(Present::Unknown)
}

/// Tras tantas veces seguidas sin que su guardián conteste (con `keep_held`, un minuto o más), se
/// dice.
const SLOW_SAY: u32 = 12;

/// Las veces seguidas que el guardián de una sesión tardó en contestar.
#[derive(Default)]
struct SlowCount {
    n: u32,
    said: bool,
}

impl SlowCount {
    /// Otra vez sin contestar: `true` si toca decirlo (la primera vez que llega a `SLOW_SAY`).
    fn slow(&mut self) -> bool {
        self.n += 1;
        let say = self.n >= SLOW_SAY && !self.said;
        self.said |= say;
        say
    }

    /// Contestó.
    fn ok(&mut self) {
        self.n = 0;
    }
}

/// Si ya puede soltarse la bandeja de una sesión que arranca.
#[derive(Debug, PartialEq, Eq)]
enum Ready {
    Wait,
    Release,
    /// Su guardián tardó en dar lo que ha sacado: retenida aún, y otra conexión.
    Reconnect,
    /// Lo que ha sacado desde que arrancó dice que no tiene channel (`Blocked` o `NoServer`).
    Refuse(prompt::Startup),
}

/// Con la caja de Claude un rato en pantalla (`REPL_SETTLE`; `since`: desde cuándo), se mira todo
/// lo que ha sacado desde que arrancó (ver `prompt::launch_refusal`): retomada con mucha
/// conversación, su saludo ya no está en pantalla.
async fn ready<R, W>(
    s: &mut prompt::Screen<R, W>,
    text: &str,
    since: &mut Option<tokio::time::Instant>,
) -> Ready
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    if !prompt::repl(text) {
        *since = None;
        return Ready::Wait;
    }
    let t = *since.get_or_insert_with(tokio::time::Instant::now);
    if t.elapsed() < REPL_SETTLE {
        return Ready::Wait;
    }
    match s.output().await {
        Ok(out) => prompt::launch_refusal(&out).map_or(Ready::Release, Ready::Refuse),
        // Sin mirarlo no se suelta: Claude podría estar tirando el channel.
        Err(prompt::Unread::Slow) => Ready::Reconnect,
        // Se cerró: nada que retener.
        Err(prompt::Unread::Closed) => Ready::Release,
    }
}

/// El enlace de la sesión `s` con el Claude `f` que corre en ella: su conversación (la de su
/// trabajo en segundo plano, si la pasó a uno) y su perfil; la cuenta, la que tuviera.
fn fresh_link(s: &Session, f: &claude::FoundClaude) -> ClaudeLink {
    ClaudeLink {
        session_id: f.info.session_id.clone(),
        config_dir: f.config_dir.clone(),
        account: s.claude.as_ref().and_then(|l| l.account.clone()),
        inside_shell: !claude::is_claude(&s.argv),
    }
}

/// El `claude` de este equipo para pedirle cosas, en una carpeta neutra (la del estado de nido:
/// el `.mcp.json` de donde se arrancó nido no cuenta).
fn claude_program(paths: &Paths) -> Option<claude::Program> {
    let path = std::env::var_os("PATH");
    let program = claude::find_program(path.as_deref(), &paths.home)?;
    let _ = std::fs::create_dir_all(&paths.state);
    Some(claude::Program {
        path: program,
        home: None,
        cwd: Some(paths.state.clone()),
        timeout: Some(CLAUDE_STOP_TIMEOUT),
    })
}

/// Lo que se espera la respuesta de otro equipo a `method`: lo de siempre y, para arrancar,
/// parar o cerrar una de sus sesiones, lo que puede tardar con margen (como la CLI).
pub fn peer_wait(method: &str) -> Duration {
    match method {
        "start" | "stop" | "restart" | "close" => SESSION_OP_WORST * 2,
        // Pegar y esperar a que Claude lo coja; o muchas teclas, con su pausa.
        "type" | "keys" => Duration::from_secs(60),
        // Las retiene el otro equipo hasta 20 s (ver `browser.rs`).
        "browser_call" | "browser_wait" => crate::browser::PEER_WAIT,
        _ => Duration::from_secs(15),
    }
}

// Los tiempos de parar y arrancar una sesión. La CLI espera `client::SESSION_OP_TIMEOUT`, que
// tiene que cubrir el peor caso (`SESSION_OP_WORST`, el de reiniciar) con margen.

/// Lo más que se espera a `claude stop` (con lo que se espera luego su salida, `OUTPUT_GRACE`).
const CLAUDE_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// Lo más que se espera a que acabe el proceso de un trabajo en segundo plano tras
/// `claude stop`.
const JOB_STOP_WAIT: Duration = Duration::from_secs(5);
/// Lo más que se espera a que acabe el guardián de una sesión que se para.
const HOLDER_STOP_WAIT: Duration = Duration::from_secs(12);
/// Lo más que se espera a que esté viva una sesión que se arranca.
const ALIVE_WAIT: Duration = Duration::from_secs(3);
/// Parar un trabajo en segundo plano, como mucho.
const JOB_STOP_WORST: Duration = Duration::from_secs(
    CLAUDE_STOP_TIMEOUT.as_secs() + claude::OUTPUT_GRACE.as_secs() + JOB_STOP_WAIT.as_secs(),
);
/// Lo más que tarda reiniciar una sesión, lo más largo: sacar el demonio de Claude Code de ella,
/// parar su trabajo, su guardián, otra vez
/// su trabajo si no se paró a la primera (antes de retomarla) y esperar a que arranque.
pub const SESSION_OP_WORST: Duration = Duration::from_secs(
    2 * JOB_STOP_WORST.as_secs()
        + launch::DAEMON_MOVE_WORST.as_secs()
        + HOLDER_STOP_WAIT.as_secs()
        + ALIVE_WAIT.as_secs(),
);

/// Para el trabajo en segundo plano `job`, vivo, del perfil `config_dir` (`None`: `~/.claude`),
/// y espera a que su proceso acabe. Bloquea.
fn stop_live_job(
    paths: &Paths,
    config_dir: Option<&std::path::Path>,
    job: &claude::Job,
) -> std::io::Result<()> {
    let cli = claude_program(paths).ok_or_else(|| std::io::Error::other("no encuentro claude"))?;
    claude::stop_job(&cli, config_dir, &job.id)?;
    // Solo se espera a su proceso mientras sea él (ver `claude::job_alive`).
    let procfs = Procfs::default();
    if launch::wait_until(|| !claude::job_alive(&procfs, job), JOB_STOP_WAIT) {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "el trabajo {} sigue en marcha tras claude stop",
            job.id
        )))
    }
}

/// Por qué no tiene channel, según lo que se vio (`Blocked` o `NoServer`).
fn refusal_of(r: &prompt::Startup) -> crate::inbox::Refusal {
    match r {
        prompt::Startup::Blocked => crate::inbox::Refusal::Blocked,
        _ => crate::inbox::Refusal::NoServer,
    }
}

fn log_refusal(why: crate::inbox::Refusal, name: &str, id: &str) {
    match why {
        crate::inbox::Refusal::Blocked => eprintln!(
            "nido: la organización de la cuenta de Claude no permite channels \
             (channelsEnabled): la sesión {name} ({id}) no recibe mensajes"
        ),
        crate::inbox::Refusal::NoServer => {
            eprintln!("nido: {name}: Claude no tiene el MCP de nido; queda sin channel")
        }
        // Ya lo dijo `claude::channels_supported`, una vez por programa.
        crate::inbox::Refusal::OldClaude => {}
        crate::inbox::Refusal::NoClaude => eprintln!(
            "nido: {name} ({id}): su Claude ya no está en marcha; queda sin channel hasta que se \
             vuelva a lanzar"
        ),
        // No sale de la pantalla de arranque: lo apunta el escaneo.
        crate::inbox::Refusal::Parked => {}
    }
}

/// Pasado el plazo sin haber soltado la bandeja (el aviso de los channels o la pregunta de
/// confiar aún en pantalla, otra pantalla, o su guardián sin contestar): se sigue mirando (sin
/// pulsar nada) hasta que Claude espere peticiones, y entonces se suelta (o se apunta que no
/// tiene channel). Solo se suelta sin mirar si se cierra la sesión (nadie atiende en su socket).
/// Si su Claude se va y la sesión sigue (p. ej. una shell de login que no le hace `exec`), sin
/// channel hasta que se vuelva a lanzar, y se deja de mirar. Si su guardián lleva mucho sin
/// contestar, se dice una vez. Mira cada vez menos (ver `keep_pace`; su Claude, cada
/// `CLAUDE_EVERY`). Es de un arranque (`holder`: su guardián, si se sabe): si la sesión se
/// reinicia, acaba sin tocar nada. Con `trusting` (de `watch_held`), sigue diciendo si está la
/// pregunta de confiar en la carpeta.
async fn keep_held(
    paths: Paths,
    mut holder: Option<launch::HolderId>,
    mut scr: Option<HolderScreen>,
    hold: crate::inbox::Hold,
    name: String,
    id: String,
    trusting: Option<Trusting>,
) {
    use prompt::Startup;
    let socket = paths.socket(&id);
    let begun = tokio::time::Instant::now();
    let mut since = None;
    let mut slow = SlowCount::default();
    // Si se ha visto su Claude: sin verlo nunca no se sabe si se fue (instalado con npm su
    // proceso es `node`, y no se encuentra).
    let mut seen = false;
    let mut claude_at = begun;
    loop {
        tokio::time::sleep(keep_pace(begun.elapsed())).await;
        // Otro guardián (reiniciada) o ninguno (se cerró): no es ya este arranque.
        let now = launch::holder_id(&paths, &id);
        match holder {
            Some(h) if now != Some(h) => return,
            Some(_) => {}
            None => holder = now,
        }
        // Antes que la pantalla: sin Claude, la de la shell no dice nada.
        if let Some(h) = holder
            && tokio::time::Instant::now() >= claude_at
        {
            claude_at = tokio::time::Instant::now() + CLAUDE_EVERY;
            match claude_with(&paths, &id, h).await {
                Present::Claude => seen = true,
                Present::NoClaude if seen => {
                    hold.refuse(crate::inbox::Refusal::NoClaude);
                    log_refusal(crate::inbox::Refusal::NoClaude, &name, &id);
                    return;
                }
                Present::Replaced => return,
                Present::NoClaude | Present::Unknown => {}
            }
        }
        if scr.is_none() {
            let Ok(s) = viewer_at(&socket).await else {
                return;
            };
            scr = Some(s);
        }
        let Some(s) = scr.as_mut() else { return };
        let text = match s.look().await {
            Ok(t) => t,
            Err(prompt::Unread::Slow) => {
                scr = None;
                said_slow(&mut slow, &name, &id);
                continue;
            }
            Err(prompt::Unread::Closed) => return,
        };
        if let Some(t) = &trusting {
            t.set(prompt::trust_screen(&text));
        }
        let r = match prompt::startup(&text) {
            r @ (Startup::NoServer | Startup::Blocked) => r,
            _ => match ready(s, &text, &mut since).await {
                Ready::Wait => {
                    slow.ok();
                    continue;
                }
                Ready::Release => return,
                Ready::Reconnect => {
                    scr = None;
                    said_slow(&mut slow, &name, &id);
                    continue;
                }
                Ready::Refuse(r) => r,
            },
        };
        let why = refusal_of(&r);
        hold.refuse(why);
        log_refusal(why, &name, &id);
        return;
    }
}

/// Otra vez sin que conteste el guardián de `keep_held`: tras `SLOW_SAY` seguidas, se dice (una
/// vez).
fn said_slow(slow: &mut SlowCount, name: &str, id: &str) {
    if slow.slow() {
        eprintln!(
            "nido: {name} ({id}): su guardián no contesta; la bandeja sigue retenida hasta que \
             conteste o se cierre"
        );
    }
}

/// ¿Sigue mereciendo aviso? Si no la has visto y sigue igual.
fn still_alerting(v: &SessionView, kind: AlertKind) -> bool {
    let waiting = v
        .claude
        .as_ref()
        .is_some_and(|c| c.running && c.status.as_deref() == Some("waiting"));
    match kind {
        AlertKind::Waiting => waiting,
        AlertKind::Finished => v.unread && !waiting,
        AlertKind::Requested => !v.alerts.is_empty(),
    }
}

/// Un aviso callado que espera (ver `AppState::alert_push`): mientras viva, otro igual de la
/// misma sesión no espera aparte. Al acabar la espera (o cancelarse), fuera.
struct Quiet<'a> {
    set: &'a std::sync::Mutex<std::collections::HashSet<(String, AlertKind)>>,
    key: (String, AlertKind),
}

impl<'a> Quiet<'a> {
    /// `None` si ya hay uno con esa clave. Se crea con el cerrojo ya suelto: uno que no entra,
    /// al tirarlo, lo cogería otra vez (y se quedaría colgado) y quitaría la clave del que espera.
    fn take(
        set: &'a std::sync::Mutex<std::collections::HashSet<(String, AlertKind)>>,
        key: (String, AlertKind),
    ) -> Option<Self> {
        let new = set.lock().expect("callados").insert(key.clone());
        new.then(|| Self { set, key })
    }
}

impl Drop for Quiet<'_> {
    fn drop(&mut self) {
        self.set.lock().expect("callados").remove(&self.key);
    }
}

/// Las que piden atención (el número sobre el icono de la app).
fn attention(sessions: &[SessionView]) -> usize {
    sessions
        .iter()
        .filter(|v| {
            still_alerting(v, AlertKind::Waiting)
                || still_alerting(v, AlertKind::Finished)
                || still_alerting(v, AlertKind::Requested)
                || v.secret.is_some()
        })
        .count()
}

impl AppState {
    /// Manda un aviso, cifrado para cada uno, a los teléfonos emparejados que pueden recibirlos
    /// (los que tienen handle en el hub). Olvida los que ya no existen. Devuelve los fallos.
    async fn push_all(
        &self,
        title: &str,
        body: &str,
        session: &str,
        badge: usize,
        urgency: Urgency,
    ) -> Vec<String> {
        self.push_sent(title, body, session, badge, urgency).await.1
    }

    /// Como [`AppState::push_all`], y además a cuántos teléfonos salió.
    async fn push_sent(
        &self,
        title: &str,
        body: &str,
        session: &str,
        badge: usize,
        urgency: Urgency,
    ) -> (usize, Vec<String>) {
        let phones: Vec<e2e::Phone> = self
            .phones
            .lock()
            .expect("teléfonos")
            .list()
            .iter()
            .filter(|p| p.handle.is_some())
            .cloned()
            .collect();
        let mut content =
            serde_json::json!({ "title": title, "body": body, "session": session, "badge": badge });
        // Sin el campo si es normal: así lo entiende también una app de antes.
        if urgency != Urgency::Normal {
            content["urgency"] = serde_json::json!(urgency);
        }
        let collapse = collapse_key(session, urgency);
        let mut sent = 0;
        let mut failed = Vec::new();
        for p in phones {
            let (Some(handle), Some(e)) = (p.handle.as_deref(), hub::seal(&p.push_key, &content))
            else {
                continue;
            };
            match self.hub.push(handle, e, &collapse).await {
                Ok(()) => sent += 1,
                Err(hub::PushError::Gone(r)) => {
                    eprintln!("nido: {} ya no recibe avisos ({r})", p.name);
                    let _ = self.phones.lock().expect("teléfonos").forget_handle(handle);
                    failed.push(format!("{}: ya no recibe avisos", p.name));
                }
                Err(hub::PushError::Other(r)) => {
                    eprintln!("nido: aviso a {} no enviado: {r}", p.name);
                    failed.push(format!("{}: {r}", p.name));
                }
            }
        }
        (sent, failed)
    }

    /// La vista de una sesión y el número del icono, según la última lista.
    fn view_and_badge(&self, id: &str) -> (Option<SessionView>, usize) {
        let l = self.views.borrow();
        (
            l.sessions.iter().find(|v| v.id == id).cloned(),
            attention(&l.sessions),
        )
    }

    async fn alert(&self, a: Alert) {
        tokio::time::sleep(match a.kind {
            AlertKind::Waiting => ALERT_DELAY,
            AlertKind::Finished => FINISHED_DELAY,
            // Van por `session_alert`/`flush_alerts`.
            AlertKind::Requested => return,
        })
        .await;
        if let Some((title, body, badge)) = self.alert_push(&a).await {
            self.push_all(&title, &body, &a.session, badge, Urgency::Normal)
                .await;
        }
    }

    /// Lo que hay que mandar por `a`, ya pasado su retraso (el título, el texto y el número del
    /// icono), o nada si ya no hace falta.
    async fn alert_push(&self, a: &Alert) -> Option<(String, String, usize)> {
        let (view, _) = self.view_and_badge(&a.session);
        let v = view.filter(|v| still_alerting(v, a.kind))?;
        // De una sesión abierta con `open`, es para su madre mientras viva: al usuario no se le
        // avisa. Se vuelve a mirar cada rato (sin lo recordado) mientras siga haciendo falta: si
        // la madre ya no está, sale el aviso.
        if Self::quiet_while_parent(a.kind)
            && let Some(by) = v.opened_by.as_deref()
        {
            // Ya espera otro aviso igual de esta sesión: sale (o no) con ese.
            let _quiet = Quiet::take(&self.quiet, (a.session.clone(), a.kind))?;
            let mut fresh = false;
            while crate::mcp_api::parent_alive(self, by, &v.id, &v.name, fresh).await {
                tokio::time::sleep(self.mcp_parents.ttl()).await;
                fresh = true;
                let (view, _) = self.view_and_badge(&a.session);
                view.filter(|v| still_alerting(v, a.kind))?;
            }
        }
        let (view, badge) = self.view_and_badge(&a.session);
        let v = view.filter(|v| still_alerting(v, a.kind))?;
        // «Terminó» solo si de verdad ha terminado: no ha vuelto a trabajar y no le quedan
        // subagentes en marcha (mirando su pantalla ahora). Sin leer sigue igual en la web y la app.
        if a.kind == AlertKind::Finished {
            if v.claude
                .as_ref()
                .is_some_and(|c| c.status.as_deref() == Some("busy"))
            {
                return None;
            }
            if self.has_subagents(&v.id).await {
                return None;
            }
            let mut pushed = self.finished_pushed.lock().expect("avisos");
            if pushed
                .get(&v.id)
                .is_some_and(|t| t.elapsed() < FINISHED_DELAY)
            {
                return None;
            }
            pushed.insert(v.id.clone(), std::time::Instant::now());
        }
        let body = match a.kind {
            AlertKind::Waiting => "Te necesita".to_owned(),
            AlertKind::Finished => match v.claude.as_ref().and_then(|c| c.title.clone()) {
                Some(t) if t != v.name => format!("Terminó · {t}"),
                _ => "Terminó".to_owned(),
            },
            AlertKind::Requested => return None,
        };
        Some((v.name.clone(), body, badge))
    }

    /// La sesión `id` tiene (o ya no) en pantalla la pregunta de confiar en la carpeta: si cambia,
    /// que se vuelva a escanear (la lista lo dice).
    pub(crate) fn set_trusting(&self, id: &str, on: bool) {
        let mut t = self.trusting.lock().expect("confiando");
        let changed = if on {
            t.insert(id.to_owned())
        } else {
            t.remove(id)
        };
        drop(t);
        if changed {
            self.refresh.notify_one();
        }
    }

    /// Si la sesión `id` tiene ahora en pantalla la pregunta de confiar en la carpeta.
    pub fn is_trusting(&self, id: &str) -> bool {
        self.trusting.lock().expect("confiando").contains(id)
    }

    /// La sesión `id` espera a que el usuario confíe en su carpeta (la pregunta de Claude al
    /// arrancar). Si la abrió otra sesión con `open`, eso solo lo puede hacer el usuario (ni nido
    /// ni su madre: `answer` se niega): se le avisa con una alerta (la 🔔 y un push), aunque viva su
    /// madre, una vez por arranque.
    pub(crate) async fn trust_waiting(self: &Arc<Self>, id: &str) {
        let Some(s) = self.registry.lock().await.get(id).cloned() else {
            return;
        };
        if s.opened_by.is_none()
            || !self
                .trust_told
                .lock()
                .expect("confianza")
                .insert(id.to_owned())
        {
            return;
        }
        let text = format!("Espera a que confíes en la carpeta {}", s.cwd.display());
        if let Some(text) = alert_text(&text) {
            let _ = self.session_alert(id, &text, Urgency::Normal).await;
        }
    }

    /// Quiere decir algo al usuario que, de una sesión abierta con `open`, es para su madre
    /// mientras viva (que pregunta o que terminó; la madre lo sabe por su espera). Las alertas que
    /// manda la propia sesión (`alert`), nunca.
    fn quiet_while_parent(kind: AlertKind) -> bool {
        matches!(kind, AlertKind::Waiting | AlertKind::Finished)
    }

    /// Si hay a quién mandar avisos: algún teléfono con handle y el hub conectado.
    fn can_push(&self) -> bool {
        let connected = self.hub.status.borrow().connected;
        connected
            && self
                .phones
                .lock()
                .expect("teléfonos")
                .list()
                .iter()
                .any(|p| p.handle.is_some())
    }

    /// Una sesión manda una alerta al usuario (`text` ya limpio, de `alert_text`) con su
    /// urgencia; ver [`AppState::session_note`].
    pub async fn session_alert(
        self: &Arc<Self>,
        id: &str,
        text: &str,
        urgency: Urgency,
    ) -> Result<(), RegistryError> {
        self.session_note(id, None, text, None, urgency).await
    }

    /// Una nota de la sesión para el usuario (`text` ya limpio): se apunta, se redibuja la lista
    /// y sale un push a los teléfonos (como mucho uno cada 30 s por sesión; las demás se juntan
    /// en el siguiente, con la urgencia más alta de las que junta). Una urgente sale aparte y al
    /// momento, como mucho una por minuto (las de más, como normales). «Sin contestar»
    /// (`NoteKind::Secret`) no lleva push: ya se avisó al preguntar. No espera al push.
    pub async fn session_note(
        self: &Arc<Self>,
        id: &str,
        kind: Option<NoteKind>,
        text: &str,
        item: Option<&str>,
        urgency: Urgency,
    ) -> Result<(), RegistryError> {
        let id = {
            let mut reg = self.registry.lock().await;
            let id = reg
                .find(id)
                .map(|s| s.id.clone())
                .ok_or_else(|| RegistryError::NotFound(id.to_owned()))?;
            reg.add_note(&id, text, now_ms(), kind, item.map(str::to_owned))?;
            id
        };
        self.scan().await;
        if kind == Some(NoteKind::Secret) || !self.can_push() {
            return Ok(());
        }
        let now = std::time::Instant::now();
        let offer = {
            let mut throttle = self.alert_throttle.lock().expect("freno");
            if urgency == Urgency::Urgent && throttle.urgent(&id, now) {
                None
            } else {
                // La segunda urgente del minuto, como normal.
                Some(throttle.offer(&id, kind, text, urgency.min(Urgency::Normal), now))
            }
        };
        let st = self.clone();
        let Some(offer) = offer else {
            let text = text.to_owned();
            tokio::spawn(async move {
                // El minuto ya contó (así otra que llegue entre tanto no sale también urgente);
                // si no sale, se devuelve.
                if !st.urgent_push(&id, kind, &text).await {
                    st.alert_throttle
                        .lock()
                        .expect("freno")
                        .spare_urgent(&id, now);
                }
            });
            return Ok(());
        };
        match offer {
            Offer::Now => {
                tokio::spawn(async move { st.flush_alerts(&id).await });
            }
            Offer::Schedule(mut d) => {
                tokio::spawn(async move {
                    // Si entre tanto salió el push de un secreto, otra espera.
                    loop {
                        tokio::time::sleep(d).await;
                        let now = std::time::Instant::now();
                        match st.alert_throttle.lock().expect("freno").due(&id, now) {
                            Some(more) => d = more,
                            None => break,
                        }
                    }
                    st.flush_alerts(&id).await;
                });
            }
            Offer::Joined => {}
        }
        Ok(())
    }

    /// Manda en un push las notas apartadas de una sesión, si aún no se han leído.
    async fn flush_alerts(&self, id: &str) {
        let Some(held) = self.alert_throttle.lock().expect("freno").take(id) else {
            return;
        };
        if !self.can_push() {
            return;
        }
        let (view, badge) = self.view_and_badge(id);
        let Some(v) = view.filter(|v| still_alerting(v, AlertKind::Requested)) else {
            return;
        };
        let host = <Self as e2e::Host>::host_name(self);
        let (title, body) = push_text(&v.name, &host, &held);
        self.push_all(&title, &body, id, badge, held.urgency).await;
    }

    /// Una alerta urgente: sale sola y al momento (sin juntarse con las que esperan al freno),
    /// con «⚠️ » delante del título, si aún no se ha leído. Dice si salió (a algún teléfono).
    async fn urgent_push(&self, id: &str, kind: Option<NoteKind>, text: &str) -> bool {
        if !self.can_push() {
            return false;
        }
        let (view, badge) = self.view_and_badge(id);
        let Some(v) = view.filter(|v| still_alerting(v, AlertKind::Requested)) else {
            return false;
        };
        let host = <Self as e2e::Host>::host_name(self);
        let held = Held {
            count: 1,
            kind,
            text: text.to_owned(),
            only_alerts: kind.is_none(),
            urgency: Urgency::Urgent,
        };
        let (title, body) = push_text(&v.name, &host, &held);
        let (sent, _) = self
            .push_sent(&format!("⚠️ {title}"), &body, id, badge, Urgency::Urgent)
            .await;
        sent > 0
    }

    /// Una sesión pide un secreto nuevo: push al momento («🔑 sesión (equipo)» / «pide
    /// «nombre»»), que cuenta para el freno de la sesión. No espera al push.
    pub(crate) async fn secret_push(self: &Arc<Self>, id: &str, secret: &str) {
        self.scan().await;
        if !self.can_push() {
            return;
        }
        self.alert_throttle
            .lock()
            .expect("freno")
            .stamp(id, std::time::Instant::now());
        let (view, badge) = self.view_and_badge(id);
        let Some(v) = view else {
            return;
        };
        let host = <Self as e2e::Host>::host_name(self);
        let title = format!("🔑 {} ({host})", v.name);
        let body = format!("pide «{secret}»");
        let (st, id) = (self.clone(), id.to_owned());
        tokio::spawn(async move {
            st.push_all(&title, &body, &id, badge, Urgency::Normal)
                .await;
        });
    }

    /// Avisa al móvil de que se emparejó un navegador (`body`: «<nombre> en <equipo>»).
    /// Un aviso (normal) de que se ha emparejado un navegador o un dispositivo, o de que ha
    /// entrado un equipo en el grupo.
    /// Si ahora no puede salir (sin hub o sin teléfono con avisos), se guarda y sale luego
    /// (`flush_notices`): es la señal de que algo se emparejó a escondidas.
    pub(crate) async fn paired_push(self: &Arc<Self>, title: &str, body: &str) {
        self.paired_pushes
            .lock()
            .expect("avisos de emparejado")
            .push(format!("{title}: {body}"));
        self.pending_notices.add(crate::notices::Notice {
            title: title.to_owned(),
            body: body.to_owned(),
            at: crate::registry::now_ms(),
        });
        self.flush_notices().await;
    }

    /// Manda los avisos de emparejado y de equipo nuevo que esperaban, si ya se puede.
    pub(crate) async fn flush_notices(self: &Arc<Self>) {
        if !self.can_push() {
            return;
        }
        for n in self.pending_notices.take() {
            let badge = attention(&self.views.borrow().sessions);
            self.push_all(&n.title, &n.body, "", badge, Urgency::Normal)
                .await;
        }
    }

    /// Avisa de los equipos y dispositivos que han llegado del grupo y no se conocían.
    pub async fn announce_arrivals(self: &Arc<Self>) {
        for a in self.group.take_arrivals() {
            match a {
                crate::group::Arrival::Member(name) => {
                    self.paired_push("Equipo nuevo en el grupo", &name).await;
                }
                crate::group::Arrival::Device(name, machine) => {
                    let body = match machine {
                        Some(m) => format!("{name} en {m}"),
                        None => name,
                    };
                    self.paired_push("Dispositivo emparejado", &body).await;
                }
            }
        }
    }

    /// Avisa al móvil de que la sesión `id` pide el secreto de navegador `secret` para `origin`.
    pub(crate) async fn browser_secret_push(
        self: &Arc<Self>,
        id: &str,
        secret: &str,
        origin: &str,
    ) {
        self.scan().await;
        if !self.can_push() {
            return;
        }
        self.alert_throttle
            .lock()
            .expect("freno")
            .stamp(id, std::time::Instant::now());
        let (view, badge) = self.view_and_badge(id);
        let Some(v) = view else {
            return;
        };
        let host = <Self as e2e::Host>::host_name(self);
        let title = format!("🔑 {} ({host})", v.name);
        let body = format!("pide «{secret}» para {origin}");
        let (st, id) = (self.clone(), id.to_owned());
        tokio::spawn(async move {
            st.push_all(&title, &body, &id, badge, Urgency::Normal)
                .await;
        });
    }

    /// Si hay algún dispositivo (teléfono o navegador) que pueda contestar: emparejado aquí o
    /// en otro equipo del grupo (entra por el grupo).
    pub(crate) fn has_devices(&self) -> bool {
        self.group.snapshot().devices.iter().any(|d| !d.removed)
    }
}

impl AppState {
    /// Si la sesión tiene ahora subagentes en marcha (según su pantalla).
    async fn has_subagents(&self, id: &str) -> bool {
        let hello = Hello {
            role: Role::Viewer,
            cols: 80,
            rows: 24,
        };
        let Ok(stream) = holder_connect(self, id, hello).await else {
            return false;
        };
        let (rd, wr) = crate::ipc::split(stream);
        let mut scr = prompt::Screen::new(rd, wr);
        let Ok(Ok(text)) = tokio::time::timeout(Duration::from_secs(3), scr.screen()).await else {
            return false;
        };
        prompt::background(&text).is_some_and(|b| !b.agents.is_empty())
    }
}

/// El llavero del tablero, para la tarea del llavero: lo que se retire o se quite aquí se cuenta
/// al resto del grupo.
impl crate::board::KeyHolder for AppState {
    fn keychain(&self) -> &crate::group::Group {
        &self.group
    }
    fn keys_changed(&self) {
        self.group_dirty.notify_one();
    }
}

impl AppState {
    /// Lo que el grupo ha dado de baja, fuera también de aquí. Por la baja en sí no se cambia la
    /// clave del tablero (ya la cambió el equipo que lo quitó); solo si el dispositivo se llevó
    /// de aquí la actual (`rotate_if_given`).
    fn apply_group(&self) {
        self.retry_owed();
        for key in self.group.removed_devices() {
            let given = self
                .phones
                .lock()
                .expect("teléfonos")
                .list()
                .iter()
                .find(|p| p.key == key)
                .map(|p| p.board_kids.clone())
                .unwrap_or_default();
            self.rotate_if_given(&given);
            #[cfg(test)]
            tests::run_apply_group_hook(self);
            let mut phones = self.phones.lock().expect("teléfonos");
            let (id, given) = phones
                .list()
                .iter()
                .find(|p| p.key == key)
                .map(|p| (Some(p.id.clone()), p.board_kids.clone()))
                .unwrap_or_default();
            let removed = phones.remove_by_key(&key);
            drop(phones);
            // Otra vez, con lo apuntado justo al quitarlo (ver `rotate_if_given`).
            self.rotate_if_given(&given);
            if let Err(e) = &removed {
                eprintln!("nido: no se pudo guardar la baja de un dispositivo: {e}");
            }
            // Aunque no se haya podido guardar: de la memoria ya ha salido.
            if let (Ok(true) | Err(_), Some(id)) = (removed, id) {
                eprintln!("nido: un dispositivo quitado en el grupo, quitado aquí");
                // Sus sesiones del hub, fuera también.
                self.hub.unsession(&id);
            }
        }
    }

    /// Un dispositivo quitado en otro equipo pudo llevarse de aquí la clave actual después de su
    /// baja, antes de que esta llegara (`api_board_keys`): la primera, creada aquí con el llavero
    /// vacío, o una que llegó aquí antes que la baja. Esa clave es posterior a la baja, así que
    /// `rotation_due` no la rotaría. Se rota si la actual está entre las activas que se le dieron
    /// (`board_kids`, que junta todas las activas que se le dieron y solo poda las retiradas).
    ///
    /// Se mira por `kid`, no por horas: no depende de los relojes de los equipos ni de empates en
    /// el mismo milisegundo, y una retirada nunca vuelve a ser activa. En una baja normal, que
    /// llega con su rotación, la actual es la nueva, que no se le dio: no se rota dos veces. Tras
    /// rotar aquí, la actual tampoco está entre ellas: no se repite.
    ///
    /// Se llama dos veces por dispositivo quitado. Antes de quitarlo de `phones`, para que si el
    /// proceso cae entre medias lo apuntado siga en el disco. Y después, con lo que tenía apuntado
    /// en el mismo cerrojo con que se quita: una petición que apuntó entre la primera mirada y la
    /// baja en `phones` (con una instantánea de antes de la baja) también se ve, y una posterior
    /// ya no encuentra su `Phone` y recibe 403. También lo usa `remove_phone`, por si el grupo ya
    /// traía la baja y no rota.
    ///
    /// Si no se puede guardar, no rota (`rotate_board_key` no da una clave que no está en el
    /// disco) y la actual queda adeudada en memoria (`board_rotation_owed`), para `retry_owed`.
    /// Tras un reinicio con la rotación aún adeudada, se pierde: es el único hueco que queda, y
    /// solo con el disco fallando. No mira lo adeudado: así, con el disco fallando, cada baja
    /// intenta solo lo suyo.
    fn rotate_if_given(&self, given: &[String]) {
        let Some(current) = self.group.board_keys().current().map(|k| k.kid.clone()) else {
            return;
        };
        if !given.contains(&current) {
            return;
        }
        match self.group.rotate_after_removal() {
            Ok(rotated) => {
                if rotated.is_some() {
                    eprintln!(
                        "nido: cambiada la clave del tablero que pudo llevarse un dispositivo quitado"
                    );
                }
            }
            Err(e) => {
                let mut owed = self.board_rotation_owed.lock().expect("deuda");
                if !owed.contains(&current) {
                    owed.push(current);
                }
                eprintln!(
                    "nido: no se pudo guardar el cambio de la clave del tablero tras una baja ({e}); se reintentará"
                );
            }
        }
    }

    /// Reintenta la rotación adeudada (`rotate_if_given`), una vez por `apply_group`: solo si la
    /// actual sigue siendo una de las adeudadas. Si ya no (otro equipo rotó, o se rotó aquí por
    /// otra baja), la deuda está pagada y no se rota de más.
    fn retry_owed(&self) {
        let mut owed = self.board_rotation_owed.lock().expect("deuda");
        if owed.is_empty() {
            return;
        }
        let current = self.group.board_keys().current().map(|k| k.kid.clone());
        if !current.is_some_and(|c| owed.contains(&c)) {
            owed.clear();
            return;
        }
        match self.group.rotate_after_removal() {
            Ok(_) => {
                owed.clear();
                eprintln!("nido: cambiada la clave del tablero que quedó pendiente tras una baja");
            }
            Err(e) => eprintln!(
                "nido: sigue sin poder guardarse el cambio de la clave del tablero ({e}); se reintentará"
            ),
        }
    }

    /// Cuenta el estado del grupo a cada equipo y junta lo que contesten. Si alguno sabía algo
    /// nuevo, se repite una vez para que lo sepan todos.
    async fn sync_group(&self) {
        for _ in 0..2 {
            let learned = e2e::sync_members(&self.group, &self.identity, |id, first| async move {
                self.hub.exchange(&id, first).await
            })
            .await;
            self.apply_group();
            if !learned {
                break;
            }
        }
    }

    /// Junta la memoria de la voz con la de cada equipo del grupo (`voice_memory::sync_with`, por
    /// el canal «peer»). Con uno que no contesta o no la conoce (un nido de antes), nada: ya se
    /// juntará otra vez. Si de alguno se aprendió algo y hay más, se repite una vez para que les
    /// llegue a todos.
    pub async fn sync_voice_memory(&self) {
        for _ in 0..2 {
            let others = self.group.others();
            let mut learned = false;
            for m in &others {
                // El código del error del otro equipo (0: no vino de él, sino de lo que contestó).
                let code = std::sync::atomic::AtomicU16::new(0);
                let r = crate::voice_memory::sync_with(&self.voice_memory, |params| {
                    let code = &code;
                    async move {
                        self.peer_member(m, crate::voice_memory::SYNC_METHOD, params)
                            .await
                            .map_err(|(c, e)| {
                                code.store(c, std::sync::atomic::Ordering::Relaxed);
                                e
                            })
                    }
                })
                .await;
                learned |= r.learned;
                if let Some(e) = r.error {
                    memory_sync_failed(m, code.into_inner(), &e);
                }
            }
            if !learned || others.len() < 2 {
                break;
            }
        }
    }

    /// Pide `method` (una herramienta del MCP, con quien llama en `params.caller`) al nido de otro
    /// equipo del grupo, por su id en el hub o su nombre, por el canal «peer» (`e2e::MODE_PEER`).
    /// Devuelve lo que conteste: lo de la herramienta o su error (en español), con el estado HTTP
    /// que tendría en la API local. Por el nombre, si hay dos equipos que se llaman igual, hay
    /// que dar el id.
    pub async fn peer(
        &self,
        member: &str,
        method: &str,
        params: serde_json::Value,
    ) -> e2e::PeerResult {
        let m = self.member(member)?;
        self.peer_member(&m, method, params).await
    }

    /// El equipo del grupo (sin este) con ese id en el hub o, si no, con ese nombre.
    pub fn member(&self, member: &str) -> Result<crate::group::Member, (u16, String)> {
        let member = member.trim();
        let others = self.group.others();
        if let Some(m) = others.iter().find(|m| m.id == member) {
            return Ok(m.clone());
        }
        let named: Vec<_> = others
            .iter()
            .filter(|m| m.name.eq_ignore_ascii_case(member))
            .collect();
        match named[..] {
            [m] => Ok(m.clone()),
            [] => Err(unknown_member(member)),
            _ => Err((400, ambiguous_member(member))),
        }
    }

    /// Como `peer`, a un miembro ya elegido.
    pub async fn peer_member(
        &self,
        m: &crate::group::Member,
        method: &str,
        params: serde_json::Value,
    ) -> e2e::PeerResult {
        if let Some(link) = self.peer_link.get() {
            return link(m.clone(), method.to_owned(), params).await;
        }
        let key = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &m.key)
            .ok()
            .and_then(|k| <[u8; 32]>::try_from(k).ok())
            .ok_or_else(|| unknown_member(&m.id))?;
        let wait = peer_wait(method);
        e2e::peer_request(&self.identity, &key, method, params, |first| {
            self.hub.exchange_within(&m.id, first, wait)
        })
        .await
    }

    /// Para las pruebas: a los demás equipos se llega con `link` y no por el hub. Solo una vez:
    /// `false` si ya había otro.
    pub fn set_peer_link(&self, link: PeerLink) -> bool {
        self.peer_link.set(link).is_ok()
    }

    /// ¿Puede llegar ahora a los demás equipos (por el hub, o el enlace de las pruebas)?
    pub fn reaches_peers(&self) -> bool {
        self.peer_link.get().is_some() || self.hub.status.borrow().connected
    }

    /// El propio estado, compartido (para lo que sigue en segundo plano).
    pub(crate) fn this(&self) -> Option<Arc<AppState>> {
        self.this.upgrade()
    }

    /// Unirse al grupo de otro equipo con su código de `nido group invite`.
    pub async fn join_group(&self, code: &str) -> Result<Vec<crate::group::MemberView>, String> {
        let c = crate::group::parse_invite(code)?;
        let Some((hub, self_id)) = self.hub.pair_info() else {
            return Err("este equipo no está conectado al hub (nido hub)".into());
        };
        let host = |u: &str| {
            u.split("://")
                .nth(1)
                .unwrap_or(u)
                .trim_end_matches('/')
                .to_owned()
        };
        if host(&hub) != host(&c.hub) {
            return Err(format!(
                "el otro equipo usa otro hub ({}); este usa {hub}",
                c.hub
            ));
        }
        let name = <Self as e2e::Host>::host_name(self);
        let hello =
            serde_json::json!({ "id": self_id, "name": name, "state": self.group.snapshot() });
        let (dial, first) = e2e::Dial::start(
            &self.identity,
            &c.key,
            Some(&c.secret),
            hello.to_string().as_bytes(),
        )?;
        let reply = self.hub.exchange(&c.id, first).await?;
        let payload = dial.finish(&reply)?;
        let theirs: crate::group::State =
            serde_json::from_slice(&payload).map_err(|e| e.to_string())?;
        // Un aviso de todo, no uno por cada equipo y dispositivo del grupo.
        self.group.merge_joining(&theirs);
        self.group_dirty.notify_one();
        let others: Vec<String> = self
            .group
            .snapshot()
            .members
            .iter()
            .filter(|m| !m.removed && m.key != self.group.own_key)
            .map(|m| m.name.clone())
            .collect();
        if let Some(st) = self.this() {
            let body = format!("con {}", others.join(", "));
            tokio::spawn(async move {
                st.paired_push("Este equipo se ha unido a un grupo", &body)
                    .await;
            });
        }
        Ok(self.group.members())
    }
}

/// El grupo: apuntarse al conectar con el hub y sincronizar cuando cambia algo (y cada 5 min).
fn spawn_group(state: Arc<AppState>) {
    spawn_group_hub(state.clone());
    let pending = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(300));
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = state.group_dirty.notified() => {
                    // Los cambios suelen venir juntos: un momento y se manda todo.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
            if state.hub.status.borrow().connected && !state.group.others().is_empty() {
                state.sync_group().await;
            } else {
                state.apply_group();
            }
            // Lo que haya traído el grupo (al sincronizar, o al entrar alguien con una
            // invitación nuestra), al móvil.
            state.announce_arrivals().await;
        }
    });
    // Los avisos que esperaban: al conectar con el hub y cada minuto (un teléfono puede dar su
    // handle en cualquier momento).
    tokio::spawn(async move {
        let state = pending;
        let mut hub = state.hub.status.subscribe();
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                r = hub.changed() => if r.is_err() { break },
            }
            if !state.pending_notices.is_empty() {
                state.flush_notices().await;
            }
        }
    });
}

/// Lo que se apunta de un equipo con el que no se pudo juntar la memoria de la voz, o nada si es
/// lo normal: que no conteste (apagado, sin conexión: 502) o no conozca la copia (un nido de
/// antes: 404, 501, o el 400 de «no se puede pedir desde otro equipo»); ya se juntará. Lo demás sí:
/// otro 400 (lo que se manda no se entiende allí), un error suyo al leer o guardar, una respuesta
/// que no se entiende (sin código, 0) o el 409 de una petición caducada, que suele ser el reloj.
fn memory_sync_message(name: &str, code: u16, e: &str) -> Option<String> {
    let old_nido = code == 400 && e.contains("no se puede pedir desde otro equipo");
    if old_nido || matches!(code, 404 | 501 | 502) {
        return None;
    }
    let mut said = format!("no se pudo juntar la memoria de la voz con {name}: {e}");
    if code == 409 {
        said.push_str(" (¿va mal el reloj de uno de los dos equipos?)");
    }
    Some(said)
}

/// ¿Se apunta ahora lo de `key`? Como mucho una vez cada hora por equipo: lo dicho de uno no
/// calla a otro.
fn memory_sync_say_now(
    said: &std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    key: &str,
    now: std::time::Instant,
) -> bool {
    let mut said = said
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if said
        .get(key)
        .is_some_and(|&t| now.saturating_duration_since(t) < Duration::from_secs(3600))
    {
        return false;
    }
    said.insert(key.to_owned(), now);
    true
}

/// Un equipo con el que no se pudo juntar la memoria de la voz: se apunta si toca (ver
/// `memory_sync_message` y `memory_sync_say_now`).
fn memory_sync_failed(m: &crate::group::Member, code: u16, e: &str) {
    static SAID: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    > = std::sync::LazyLock::new(Default::default);
    if let Some(msg) = memory_sync_message(&m.name, code, e)
        && memory_sync_say_now(&SAID, &m.id, std::time::Instant::now())
    {
        eprintln!("nido: {msg}");
    }
}

/// Lo más que se espera, al azar, antes de juntar la memoria de la voz al conectar con el hub o
/// al entrar o salir un equipo del grupo: todos los equipos se enteran a la vez (al volver el hub,
/// o con el grupo nuevo) y, sin esperar, se juntarían todos con todos en el mismo momento.
const MEMORY_SYNC_JITTER: Duration = Duration::from_secs(10);

/// Una espera al azar entre 0 y [`MEMORY_SYNC_JITTER`] (sin azar, ninguna).
fn memory_sync_jitter() -> Duration {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        return Duration::ZERO;
    }
    let ms = MEMORY_SYNC_JITTER.as_millis() as u64;
    Duration::from_millis(u64::from_le_bytes(b) % (ms + 1))
}

/// La memoria de la voz, en todos los equipos del grupo: se junta con la de los demás con cada
/// cambio de aquí (un momento después, por si vienen juntos), al conectar con el hub y cuando
/// entra o sale un equipo del grupo (las dos, tras una espera al azar: ver
/// [`MEMORY_SYNC_JITTER`]) y cada 5 min (por lo que se perdiera estando sin conexión).
fn spawn_voice_memory(st: Arc<AppState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(300));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut changes = st.voice_memory.subscribe();
        let mut status = st.hub.status.subscribe();
        let mut revision = st.group.subscribe();
        let ids = |st: &AppState| -> Vec<String> {
            st.group.others().into_iter().map(|m| m.id).collect()
        };
        let mut members = ids(&st);
        let mut connected = st.hub.status.borrow().connected;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                r = changes.changed() => {
                    if r.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    changes.borrow_and_update();
                }
                r = status.changed() => {
                    if r.is_err() {
                        return;
                    }
                    // Solo al conectar: el estado cambia también con la cuenta y otras cosas.
                    let was = std::mem::replace(&mut connected, status.borrow_and_update().connected);
                    if was || !connected {
                        continue;
                    }
                    tokio::time::sleep(memory_sync_jitter()).await;
                }
                r = revision.changed() => {
                    if r.is_err() {
                        return;
                    }
                    revision.borrow_and_update();
                    let now = ids(&st);
                    if now == members {
                        continue;
                    }
                    members = now;
                    tokio::time::sleep(memory_sync_jitter()).await;
                }
            }
            if st.hub.status.borrow().connected && !st.group.others().is_empty() {
                st.sync_voice_memory().await;
            }
        }
    });
}

/// El grupo y el hub: al conectar, apuntarse con el id que da el hub (`set_self`) y mandarle los
/// ids de los otros equipos del grupo; después, cada vez que cambie el grupo. `send_group` solo
/// los manda si la lista cambió en esta conexión: la revisión sube también con los dispositivos,
/// los nombres o las horas.
fn spawn_group_hub(st: Arc<AppState>) {
    tokio::spawn(async move {
        let mut status = st.hub.status.subscribe();
        let mut revision = st.group.subscribe();
        // Lo primero, como si hubiera cambiado la conexión.
        let mut connection = true;
        loop {
            // Apuntarse solo si cambió la conexión: cada cambio del grupo no es una ronda más de
            // sincronización.
            if connection {
                let s = status.borrow_and_update().clone();
                if s.connected
                    && let Some(id) = &s.id
                {
                    st.group
                        .set_self(id, &<AppState as e2e::Host>::host_name(&st));
                    st.group_dirty.notify_one();
                }
            }
            // Vista la revisión, y el guard suelto antes de leer el grupo.
            let _ = *revision.borrow_and_update();
            let others = st
                .group
                .members()
                .into_iter()
                .filter(|m| !m.me)
                .map(|m| m.id)
                .collect();
            st.hub.send_group(others);
            // Después del grupo, y una vez por conexión (lo demás lo descarta `send_devices`).
            let devices = st
                .phones
                .lock()
                .expect("teléfonos")
                .list()
                .iter()
                .map(|p| p.id.clone())
                .collect();
            st.hub.send_devices(devices);
            connection = tokio::select! {
                r = status.changed() => if r.is_err() { return } else { true },
                r = revision.changed() => if r.is_err() { return } else { false },
            };
        }
    });
}

/// Lo de segundo plano como se manda: cada cosa con desde cuándo (ms) en vez de cuánto lleva.
pub fn background_json(bg: &prompt::Background) -> serde_json::Value {
    let now = now_ms();
    let since = |secs: u64| now.saturating_sub(secs * 1000);
    let agents: Vec<serde_json::Value> = bg
        .agents
        .iter()
        .map(|a| serde_json::json!({ "kind": a.kind, "task": a.task, "since": since(a.elapsed) }))
        .collect();
    let oldest = bg.agents.iter().map(|a| a.elapsed).max();
    serde_json::json!({ "agents": agents, "shells": bg.shells, "since": oldest.map(since) })
}

/// La sesión va con la cuenta de Claude que cambia nido: sin perfil propio (`account`) y con la
/// configuración de siempre (`~/.claude`).
/// El enlace a Claude de la sesión `s` si es de la cuenta de Claude por defecto: no si es de
/// utebo/ia (por su marca, aunque su perfil fuera otro).
pub(crate) fn claude_account(s: &Session, home: &std::path::Path) -> Option<ClaudeLink> {
    if s.provider.is_some() {
        return None;
    }
    s.claude.clone().filter(|l| default_account(l, home))
}

pub(crate) fn default_account(link: &ClaudeLink, home: &std::path::Path) -> bool {
    link.account.is_none()
        && link
            .config_dir
            .as_ref()
            .is_none_or(|d| *d == claude::default_config_dir(home))
}

/// Si alguna de estas sesiones (con la cuenta por defecto) está parada por el límite según su
/// transcripción, se lo dice a las cuentas con la hora del aviso más reciente.
async fn report_limit(accounts: Arc<accounts::Accounts>, home: PathBuf, links: Vec<ClaudeLink>) {
    let at = tokio::task::spawn_blocking(move || {
        links
            .iter()
            .filter_map(|l| {
                let config = l
                    .config_dir
                    .clone()
                    .unwrap_or_else(|| claude::default_config_dir(&home));
                crate::transcript::find(&config, &l.session_id)
                    .and_then(|p| crate::transcript::limit_stop(&p))
            })
            .max()
    })
    .await
    .ok()
    .flatten();
    if let Some(at) = at {
        accounts.limit_seen(at).await;
    }
}

/// Lo que se dice en el registro al seguir con la cuenta activa en una conversación de otra.
fn other_account_said(name: &str) -> String {
    format!("nido: «{name}»: la conversación era de otra cuenta; sigue con la activa")
}

/// Contesta en la sesión `id` la pregunta de Claude de qué hacer con una conversación de otra
/// cuenta (ver `prompt::accept_other_account`). Un fallo se dice una vez (`failed`), hasta que
/// la pregunta se vaya.
async fn accept_other_account(
    st: Arc<AppState>,
    id: String,
    name: String,
    failed: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
) {
    let hello = Hello {
        role: Role::Viewer,
        cols: 80,
        rows: 24,
    };
    let Ok(stream) = holder_connect(&st, &id, hello).await else {
        return;
    };
    let (rd, wr) = crate::ipc::split(stream);
    let mut scr = prompt::Screen::new(rd, wr);
    let _one = st.turn(&id).await;
    match prompt::accept_other_account(&mut scr).await {
        Ok(true) => {
            failed.lock().expect("otra cuenta").remove(&id);
            eprintln!("{}", other_account_said(&name));
        }
        Ok(false) => {}
        Err(e) => {
            if failed.lock().expect("otra cuenta").insert(id) {
                eprintln!("nido: «{name}»: {e}");
            }
        }
    }
}

/// Cuántas veces se retoma como mucho, en una hora, una sesión parada por otra cuenta.
const OTHER_ACCOUNT_RESUMES_PER_HOUR: usize = 3;

/// Lo que se sabe de las paradas por otra cuenta de una sesión (ver `resume_other_account`).
#[derive(Debug, Default)]
struct AccountResumes {
    /// La hora de la última parada que se ha retomado (o intentado, ya conectados).
    last: Option<u64>,
    /// Se está retomando ahora.
    busy: bool,
    /// Cuándo se ha retomado (ms), para el tope por hora.
    recent: Vec<u64>,
}

type Resumes = Arc<std::sync::Mutex<std::collections::HashMap<String, AccountResumes>>>;

/// ¿Toca retomar una sesión parada a medias porque su conversación era de otra cuenta? `stop`:
/// la hora del aviso en su transcripción (`transcript::other_account_stop`); `since`: desde
/// cuándo vale (el arranque de nido o el de la sesión, el último: lo de antes lo dejó así alguien,
/// o es otro Claude); `r`: lo hecho con ella. Una vez por parada, y como mucho
/// `OTHER_ACCOUNT_RESUMES_PER_HOUR` en una hora. Devuelve la hora de la parada a retomar.
fn other_account_resume_due(
    stop: Option<u64>,
    since: u64,
    r: &AccountResumes,
    now: u64,
) -> Option<u64> {
    let at = stop?;
    let hour_ago = now.saturating_sub(3600 * 1000);
    if r.busy
        || r.last == Some(at)
        || at <= since
        || r.recent.iter().filter(|t| **t > hour_ago).count() >= OTHER_ACCOUNT_RESUMES_PER_HOUR
    {
        return None;
    }
    Some(at)
}

/// Retoma la sesión `id`, que se paró a medias (a la hora `at`) porque, tras un cambio de cuenta
/// (automático, a mano o desde otro sitio), su conversación era de otra: Claude no pregunta qué
/// hacer hasta que se le manda algo. Se le dice que siga (`prompt::resume_after_other_account`,
/// que contesta la pregunta y, si no lo mandó, lo vuelve a escribir). Solo con el turno de la
/// sesión, si sigue parada igual, sin Claude trabajando y con la caja vacía.
async fn resume_other_account(
    st: Arc<AppState>,
    id: String,
    name: String,
    path: PathBuf,
    at: u64,
    resumes: Resumes,
) {
    /// Al acabar (como sea), ya no se está retomando.
    struct Done(Resumes, String);
    impl Drop for Done {
        fn drop(&mut self) {
            if let Some(r) = self.0.lock().expect("retomadas").get_mut(&self.1) {
                r.busy = false;
            }
        }
    }
    let _done = Done(resumes.clone(), id.clone());
    let hello = Hello {
        role: Role::Viewer,
        cols: 80,
        rows: 24,
    };
    // Sin conectar no cuenta: se volverá a mirar.
    let Ok(stream) = holder_connect(&st, &id, hello).await else {
        return;
    };
    {
        let mut all = resumes.lock().expect("retomadas");
        let r = all.entry(id.clone()).or_default();
        r.last = Some(at);
        r.recent.push(now_ms());
        let hour_ago = now_ms().saturating_sub(3600 * 1000);
        r.recent.retain(|t| *t > hour_ago);
    }
    let (rd, wr) = crate::ipc::split(stream);
    let mut scr = prompt::Screen::new(rd, wr);
    let _one = st.turn(&id).await;
    // Entretanto puede haber seguido (alguien le ha escrito): solo si sigue igual.
    let still = tokio::task::spawn_blocking(move || crate::transcript::other_account_stop(&path))
        .await
        .ok()
        .flatten();
    if still != Some(at) {
        return;
    }
    let Ok(Ok(text)) = tokio::time::timeout(Duration::from_secs(3), scr.screen()).await else {
        return;
    };
    if prompt::working(&text) {
        return;
    }
    if prompt::input_box(&text).is_some_and(|b| !b.is_empty()) {
        eprintln!(
            "nido: «{name}»: se paró porque la conversación era de otra cuenta, pero hay algo \
             escrito en su caja: no se toca"
        );
        return;
    }
    match prompt::resume_after_other_account(&mut scr).await {
        Ok(r) => {
            if r.resumed {
                // Ya retomada: si esperaba cupo (`wait_quota`), no se la despierta otra vez.
                st.quota_waits.forget(&id);
                eprintln!(
                    "nido: «{name}»: se paró a medias porque la conversación era de otra cuenta; \
                     se le ha dicho que siga"
                );
            }
            if r.other_account {
                eprintln!("{}", other_account_said(&name));
            }
        }
        Err(e) => eprintln!(
            "nido: «{name}»: se paró porque la conversación era de otra cuenta y no se ha podido \
             retomar: {e}"
        ),
    }
}

/// Lo que se le dice al usuario cuando Claude pregunta de qué cuenta es la conversación y nido
/// no reconoce sus opciones (ver `prompt::OtherAccount::Unknown`).
fn unknown_account_said(name: &str) -> String {
    format!(
        "{name}: Claude pregunta de qué cuenta es la conversación y nido no ha reconocido las \
         opciones; contéstala tú en la terminal"
    )
}

/// Avisa al usuario (un aviso normal, como los de las sesiones) de que en `id` Claude pregunta
/// de qué cuenta es la conversación y nido no sabe contestarla.
async fn tell_unknown_account(st: Arc<AppState>, id: String, name: String) {
    let said = unknown_account_said(&name);
    eprintln!("nido: {said}");
    if let Some(text) = alert_text(&said) {
        let _ = st.session_alert(&id, &text, Urgency::Normal).await;
    }
}

/// La parada por otra cuenta de la sesión `id` según su transcripción (su hora, si lo último es
/// ese aviso), cuándo arrancó su guardián (ms) y la transcripción. `None` si no se encuentra.
async fn other_account_stop_of(
    st: &AppState,
    id: &str,
) -> Option<(Option<u64>, Option<u64>, PathBuf)> {
    let l = st
        .registry
        .lock()
        .await
        .get(id)
        .and_then(|x| x.claude.clone())?;
    let config = l
        .config_dir
        .clone()
        .unwrap_or_else(|| claude::default_config_dir(&st.paths.home));
    let (paths, id) = (st.paths.clone(), id.to_owned());
    tokio::task::spawn_blocking(move || {
        let p = crate::transcript::find(&config, &l.session_id)?;
        let holder = launch::holder_started(&paths, &id)
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64);
        Some((crate::transcript::other_account_stop(&p), holder, p))
    })
    .await
    .ok()
    .flatten()
}

/// Cada 10 s mira la pantalla de las sesiones con Claude en marcha: si tiene subagentes u órdenes
/// en segundo plano (aunque él esté esperando, siguen trabajando), y si se ha quedado parada por
/// el límite de uso (ver `Accounts::limit_seen`), o preguntando de qué cuenta es la conversación
/// (ver `accept_other_account`) o parada a medias por eso (ver `resume_other_account`).
fn spawn_background(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Las que preguntan de qué cuenta es la conversación y no se han podido contestar (para
        // decirlo una vez).
        let account_failed: Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
            Default::default();
        // Lo hecho con las paradas por otra cuenta de cada sesión; y desde cuándo valen.
        let resumes: Resumes = Default::default();
        let started = now_ms();
        // Las que preguntan de qué cuenta es la conversación sin que se reconozcan sus opciones:
        // cuántas vueltas seguidas (al pasar de una, se avisa al usuario, una vez por pregunta).
        let mut unknown: std::collections::HashMap<String, u32> = Default::default();
        // Las que tenían el aviso del límite en pantalla la vez anterior (`None` la primera: lo
        // que ya estaba al arrancar nido no es nuevo).
        let mut limited: Option<std::collections::HashSet<String>> = None;
        loop {
            tick.tick().await;
            let sessions = state.views.borrow().sessions.clone();
            let sessions_ids: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();
            let mut seen = std::collections::HashMap::new();
            let mut limited_now = std::collections::HashSet::new();
            // Las que se han intentado mirar y no se ha podido.
            let mut unread = std::collections::HashSet::new();
            for s in sessions {
                if !s.alive || !s.claude.as_ref().is_some_and(|c| c.running) {
                    continue;
                }
                unread.insert(s.id.clone());
                let hello = Hello {
                    role: Role::Viewer,
                    cols: 80,
                    rows: 24,
                };
                let Ok(stream) = holder_connect(&state, &s.id, hello).await else {
                    continue;
                };
                let (rd, wr) = crate::ipc::split(stream);
                let mut scr = prompt::Screen::new(rd, wr);
                let Ok(Ok(text)) = tokio::time::timeout(Duration::from_secs(3), scr.screen()).await
                else {
                    continue;
                };
                if let Some(bg) = prompt::background(&text) {
                    seen.insert(s.id.clone(), background_json(&bg));
                }
                unread.remove(&s.id);
                // Tras un cambio de cuenta, Claude pregunta de quién es la conversación y deja la
                // sesión parada: se sigue con la activa (con o sin cambio automático).
                let account = prompt::other_account(&text);
                let asking = account.is_some();
                if account == Some(prompt::OtherAccount::Unknown) {
                    let n = unknown.entry(s.id.clone()).or_default();
                    *n += 1;
                    if *n == 2 {
                        tokio::spawn(tell_unknown_account(
                            state.clone(),
                            s.id.clone(),
                            s.name.clone(),
                        ));
                    }
                } else {
                    unknown.remove(&s.id);
                }
                if asking {
                    tokio::spawn(accept_other_account(
                        state.clone(),
                        s.id.clone(),
                        s.name.clone(),
                        account_failed.clone(),
                    ));
                } else {
                    account_failed.lock().expect("otra cuenta").remove(&s.id);
                }
                // Si se ha parado a medias por eso (sin pregunta: Claude no la hace hasta que se
                // le manda algo), se le dice que siga. Solo se mira la transcripción con el aviso
                // rojo en pantalla. Las de utebo/ia no son de ninguna cuenta de Claude: no se
                // retoman por esto (como tampoco tras el límite, ver `claude_account`).
                let stop = if s.provider.is_none() && !asking && prompt::other_account_notice(&text)
                {
                    other_account_stop_of(&state, &s.id).await
                } else {
                    None
                };
                // Mientras, Claude guarda lo que le llegue por el channel: que no se vuelva a dar.
                state.inbox.other_account(
                    &s.id,
                    asking || stop.as_ref().is_some_and(|x| x.0.is_some()),
                );
                if let Some((stop, holder, path)) = stop
                    && !prompt::working(&text)
                    && prompt::parse(&text).is_none()
                    && prompt::input_box(&text).as_deref() == Some("")
                {
                    let since = started.max(holder.unwrap_or(0));
                    let mut all = resumes.lock().expect("retomadas");
                    let r = all.entry(s.id.clone()).or_default();
                    if let Some(at) = other_account_resume_due(stop, since, r, now_ms()) {
                        r.busy = true;
                        tokio::spawn(resume_other_account(
                            state.clone(),
                            s.id.clone(),
                            s.name.clone(),
                            path,
                            at,
                            resumes.clone(),
                        ));
                    }
                }
                if s.claude.as_ref().is_some_and(|c| c.account.is_none())
                    && prompt::limit_on_screen(&text)
                {
                    limited_now.insert(s.id.clone());
                }
            }
            // Lo de las sesiones que ya no están.
            {
                let ids: std::collections::HashSet<&str> =
                    sessions_ids.iter().map(String::as_str).collect();
                resumes
                    .lock()
                    .expect("retomadas")
                    .retain(|id, _| ids.contains(id.as_str()));
                account_failed
                    .lock()
                    .expect("otra cuenta")
                    .retain(|id| ids.contains(id.as_str()));
                unknown.retain(|id, _| ids.contains(id.as_str()));
            }
            // Las que no se han podido mirar esta vez siguen como estaban (si no, al volver a
            // verlas parecería un aviso nuevo).
            if let Some(before) = &limited {
                limited_now.extend(before.intersection(&unread).cloned());
            }
            // Un aviso del límite que no estaba: si su transcripción lo confirma (la pantalla
            // sola puede engañar), la cuenta por defecto se ha quedado sin uso.
            let new: Vec<String> = match &limited {
                Some(before) => limited_now
                    .iter()
                    .filter(|id| !before.contains(*id))
                    .cloned()
                    .collect(),
                None => Vec::new(),
            };
            if !new.is_empty() && state.accounts.view().auto_switch {
                let links: Vec<ClaudeLink> = {
                    let reg = state.registry.lock().await;
                    new.iter()
                        .filter_map(|id| {
                            reg.get(id)
                                .and_then(|x| claude_account(x, &state.paths.home))
                        })
                        .collect()
                };
                if !links.is_empty() {
                    // Sin esperar aquí al cerrojo de las cuentas (una medida en curso lo tiene).
                    tokio::spawn(report_limit(
                        state.accounts.clone(),
                        state.paths.home.clone(),
                        links,
                    ));
                }
            }
            limited = Some(limited_now);
            let changed = {
                let mut cur = state.background.lock().expect("segundo plano");
                // Sin cambios de qué hay (el «desde» se mueve un poco en cada lectura): no se avisa.
                let shape = |m: &std::collections::HashMap<String, serde_json::Value>| {
                    let mut v: Vec<String> = m
                        .iter()
                        .map(|(k, b)| {
                            let tasks: Vec<&str> = b["agents"]
                                .as_array()
                                .map(|a| a.iter().filter_map(|x| x["task"].as_str()).collect())
                                .unwrap_or_default();
                            format!("{k}:{}:{}", b["shells"], tasks.join("|"))
                        })
                        .collect();
                    v.sort();
                    v
                };
                let changed = shape(&cur) != shape(&seen);
                if changed {
                    *cur = seen;
                }
                changed
            };
            if changed {
                state.refresh.notify_one();
            }
        }
    });
}

/// Cada cuánto se mira si lo dado a los `nido mcp` está ya en la transcripción de su sesión.
const DELIVERY_TICK: Duration = Duration::from_secs(2);

/// Cada `DELIVERY_TICK`, en las sesiones con mensajes dados que aún no se ven en su
/// transcripción (y solo en ellas), mira lo nuevo de la transcripción y vuelve a dar lo que toque
/// (ver `mcp_api::check_delivery`).
pub fn spawn_delivery_watch(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(DELIVERY_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last = tokio::time::Instant::now();
        loop {
            tick.tick().await;
            let elapsed = last.elapsed();
            last = tokio::time::Instant::now();
            for id in state.inbox.outstanding() {
                crate::mcp_api::check_delivery(&state, &id, Some(elapsed)).await;
            }
        }
    });
}

/// Cada cuánto se borra lo caducado de secretos y envíos.
const CLEANUP_EVERY: Duration = Duration::from_secs(10 * 60);

/// Al arrancar y cada `CLEANUP_EVERY`: secretos recordados vencidos, sin recordar de más de
/// 24 h, envíos de más de 7 días o por encima del tope, y lo de sesiones que ya no existen.
fn spawn_cleanup(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(CLEANUP_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let st = state.clone();
            let _ = tokio::task::spawn_blocking(move || {
                // Con el registro cogido mientras se limpia: una sesión que se cree a la vez no
                // puede guardar nada antes de estar en él, así que no se le borra lo recién
                // guardado por no estar en una lista vieja.
                let reg = st.registry.blocking_lock();
                let ids: std::collections::HashSet<&str> =
                    reg.sessions().iter().map(|s| s.id.as_str()).collect();
                let now = now_ms();
                st.secrets.prune(now, |id| ids.contains(id));
                st.outbox.prune(now, |id| ids.contains(id));
            })
            .await;
        }
    });
}

/// Cada 2 s (o al pedirlo) vuelve a mirar el estado.
pub fn spawn_scanner(state: Arc<AppState>) {
    spawn_group(state.clone());
    spawn_voice_memory(state.clone());
    crate::utebo::spawn(state.clone());
    spawn_background(state.clone());
    spawn_startup_watch(state.clone());
    spawn_delivery_watch(state.clone());
    spawn_cleanup(state.clone());
    // Los avisos al móvil, según los cambios que vea `scan`.
    if let Some(mut rx) = state.alerts_rx.lock().expect("avisos").take() {
        let st = state.clone();
        tokio::spawn(async move {
            while let Some(a) = rx.recv().await {
                if !st.can_push() {
                    continue;
                }
                let st = st.clone();
                tokio::spawn(async move { st.alert(a).await });
            }
        });
    }
    // La conexión con el hub (si hay uno configurado).
    hub::spawn(state.hub.clone(), state.clone());
    // La copia del tablero, al día con el hub mientras haya conexión.
    {
        let st = state.clone();
        crate::board::spawn(state.board.clone(), move || st.group.board_keys());
    }
    // El llavero: recifrar lo cifrado con claves retiradas y quitar las que no usa nadie.
    crate::board::spawn_upkeep(state.board.clone(), state.clone());
    // El resumen del plan de las sesiones en sus enlaces del tablero, y el cierre y la limpieza
    // de los de las sesiones que ya no están.
    crate::board_progress::spawn(state.clone());
    // Los avisos de las suscripciones entre sesiones.
    crate::subscriptions::spawn(state.clone());
    // Los navegadores, al día con el grupo.
    crate::browser::spawn(state.clone());
    // Las sesiones que esperan a que haya cupo (`wait_quota`).
    crate::quota_wait::spawn(state.clone());
    // Las cuentas de Claude: lo que gasta cada una, mirado de vez en cuando.
    state.accounts.spawn(state.paths.home.clone());
    // Tras un cambio automático de cuenta, las sesiones paradas por el límite siguen con la nueva.
    {
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                st.accounts.auto_switched().notified().await;
                let resumed = resume_limited(&st).await;
                if !resumed.is_empty() {
                    eprintln!(
                        "nido: retomadas tras el cambio de cuenta: {}",
                        resumed.join(", ")
                    );
                }
            }
        });
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = state.refresh.notified() => {}
            }
            state.scan().await;
        }
    });
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/v1/info", get(api_info))
        .route("/api/v1/browse", get(api_browse))
        .route("/api/v1/accounts", get(api_accounts))
        .route("/api/v1/accounts/switch", post(api_switch_account))
        .route("/api/v1/accounts/login", post(api_login_start))
        .route("/api/v1/accounts/login/finish", post(api_login_finish))
        .route("/api/v1/accounts/auto", post(api_accounts_auto))
        .route("/api/v1/utebo", get(api_utebo))
        .route(
            "/api/v1/utebo/key",
            axum::routing::put(api_utebo_key).delete(api_utebo_key_delete),
        )
        .route(
            "/api/v1/accounts/{number}",
            axum::routing::delete(api_remove_account),
        )
        .route("/api/v1/e2e", get(ws_e2e))
        .route("/api/v1/browsers", get(crate::browser::api_list))
        .route("/api/v1/browsers/pair", post(crate::browser::api_pair))
        .route("/api/v1/browsers/tools", get(crate::browser::api_tools))
        .route("/api/v1/browsers/select", post(crate::browser::api_select))
        .route(
            "/api/v1/browsers/call",
            post(crate::browser::api_call).layer(DefaultBodyLimit::max(crate::browser::CALL_BODY)),
        )
        .route("/api/v1/browsers/cancel", post(crate::browser::api_cancel))
        .route(
            "/api/v1/browsers/{id}",
            axum::routing::delete(crate::browser::api_remove).patch(crate::browser::api_rename),
        )
        .route("/api/v1/pair", post(api_pair).delete(api_pair_stop))
        .route("/api/v1/group", get(api_group))
        .route("/api/v1/group/invite", post(api_group_invite))
        .route("/api/v1/group/join", post(api_group_join))
        .route(
            "/api/v1/group/members/{id}",
            axum::routing::delete(api_group_remove),
        )
        .route("/api/v1/phones", get(api_phones))
        .route("/api/v1/phones/me", axum::routing::delete(api_remove_me))
        .route(
            "/api/v1/phones/{id}",
            axum::routing::delete(api_remove_phone),
        )
        .route("/api/v1/hub", get(api_hub).post(api_set_hub))
        .route("/api/v1/push/test", post(api_push_test))
        .route("/api/v1/voice/token", post(api_voice_token))
        .route("/api/v1/hub/session", post(api_hub_session))
        .route("/api/v1/board/keys", get(api_board_keys))
        // La memoria de la voz: cada ruta tiene que mirar `paired_device` antes que nada y estar
        // en `memory_routes()` de las pruebas, que comprueban que el token de este equipo no vale.
        .route(
            "/api/v1/voice/memory",
            get(api_voice_memory).delete(api_voice_memory_forget),
        )
        .route(
            "/api/v1/voice/memory/notes",
            post(api_voice_note_add).layer(DefaultBodyLimit::max(MEMORY_BODY)),
        )
        .route(
            "/api/v1/voice/memory/notes/{id}",
            axum::routing::delete(api_voice_note_delete),
        )
        .route(
            "/api/v1/voice/memory/calls",
            post(api_voice_call_put).layer(DefaultBodyLimit::max(MEMORY_BODY)),
        )
        .route("/api/v1/voice/consultas", post(api_voice_consultas))
        .route("/api/v1/sessions", get(api_list).post(api_create))
        .route("/api/v1/conversations", get(api_conversations))
        .route(
            "/api/v1/sessions/{id}",
            axum::routing::patch(api_update).delete(api_delete),
        )
        .route("/api/v1/folders/rename", post(api_rename_folder))
        .route("/api/v1/folders/order", post(api_order_folders))
        .route("/api/v1/sessions/order", post(api_order_sessions))
        .route("/api/v1/sessions/{id}/start", post(api_start))
        .route("/api/v1/sessions/{id}/seen", post(api_seen))
        .route("/api/v1/sessions/{id}/alert", post(api_alert))
        .route(
            "/api/v1/sessions/{id}/items",
            get(crate::deliver::api_items),
        )
        .route("/api/v1/sessions/{id}/plan", get(api_plan))
        .route(
            "/api/v1/sessions/{id}/items/{item}",
            get(crate::deliver::api_item).delete(crate::deliver::api_dismiss_item),
        )
        .route(
            "/api/v1/sessions/{id}/secret",
            post(crate::deliver::api_secret_answer)
                .layer(DefaultBodyLimit::max(crate::deliver::MAX_ANSWER)),
        )
        .route(
            "/api/v1/sessions/{id}/browser-secret",
            post(crate::browser_secrets::api_answer)
                .layer(DefaultBodyLimit::max(crate::deliver::MAX_ANSWER)),
        )
        .route(
            "/api/v1/browser-secrets",
            get(crate::browser_secrets::api_list),
        )
        .route(
            "/api/v1/browser-secrets/{name}",
            axum::routing::delete(crate::browser_secrets::api_remove),
        )
        .route("/api/v1/secrets", get(crate::deliver::api_secrets))
        .route(
            "/api/v1/secrets/{name}",
            axum::routing::delete(crate::deliver::api_forget_secret),
        )
        .route("/api/v1/sessions/{id}/answer", post(api_answer))
        .route("/api/v1/sessions/{id}/mode", post(api_mode))
        .route("/api/v1/sessions/{id}/model", post(api_model))
        .route("/api/v1/sessions/{id}/queue/send", post(api_queue_send))
        .route("/api/v1/sessions/{id}/queue/edit", post(api_queue_edit))
        .route("/api/v1/sessions/{id}/stop", post(api_stop))
        .route("/api/v1/sessions/{id}/restart", post(api_restart))
        .route("/api/v1/sessions/{id}/privilege", post(api_privilege))
        .route("/api/v1/sessions/{id}/history", get(api_history))
        .route("/api/v1/sessions/{id}/chat", get(api_chat))
        .route("/api/v1/search", get(api_search))
        .route("/api/v1/sessions/{id}/live", get(ws_live))
        .route("/api/v1/sessions/{id}/term", get(ws_term))
        .route("/api/v1/events", get(ws_events))
        .route("/api/v1/mcp/inbox", get(crate::mcp_api::api_inbox))
        .route("/api/v1/mcp/inbox/ack", post(crate::mcp_api::api_inbox_ack))
        .route("/api/v1/mcp/alerts", get(crate::mcp_api::api_alerts))
        .route("/api/v1/mcp/{tool}", post(crate::mcp_api::api_mcp))
        .route(
            "/api/v1/upload",
            post(upload::api_upload).layer(DefaultBodyLimit::max(upload::MAX_BYTES)),
        )
        .layer(middleware::from_fn_with_state(state.clone(), auth::guard))
        // Por fuera de todo (también de `guard`): el idioma de los mensajes, según la petición.
        .layer(middleware::from_fn(i18n::lang_layer))
        .with_state(state)
}

/// Lo único que atiende la escucha de los navegadores: su WebSocket.
pub fn browser_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route(crate::browser::WS_PATH, get(crate::browser::ws))
        .layer(middleware::from_fn_with_state(state.clone(), auth::guard))
        .layer(middleware::from_fn(i18n::lang_layer))
        .with_state(state)
}

/// La escucha interna (loopback, puerto efímero) a la que van los flujos del túnel de los
/// navegadores: aparte de la de la API, para que por ellos no se llegue a nada más, ni con
/// peticiones encadenadas en la misma conexión.
pub async fn serve_browsers(state: Arc<AppState>) -> std::io::Result<std::net::SocketAddr> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    if state.browser_addr.set(addr).is_err() {
        return Err(std::io::Error::other("ya había escucha de navegadores"));
    }
    let app = browser_router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            eprintln!("nido: la escucha de los navegadores se cerró: {e}");
        }
    });
    Ok(addr)
}

fn unknown_member(member: &str) -> (u16, String) {
    (404, format!("«{member}» no es ningún equipo del grupo"))
}

/// Hay más de un equipo con ese nombre: hay que dar su id.
pub(crate) fn ambiguous_member(member: &str) -> String {
    format!("hay varios equipos «{member}» en el grupo: usa su id")
}

/// Un error para la app o la web, en el idioma de la petición.
pub fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": tr(&msg.into()) })),
    )
        .into_response()
}

fn registry_error(e: RegistryError) -> Response {
    error(registry_status(&e), e.to_string())
}

/// El código HTTP de un error del registro.
pub(crate) fn registry_status(e: &RegistryError) -> StatusCode {
    match e {
        RegistryError::NotFound(_) => StatusCode::NOT_FOUND,
        RegistryError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    }
}

async fn api_info(State(st): State<Arc<AppState>>) -> Response {
    // Copiada, sin quedarse con el estado del hub mientras se arma lo demás.
    let account = st.hub.status.borrow().account.clone();
    Json(serde_json::json!({
        "name": env!("CARGO_PKG_NAME"),
        "version": env!("CARGO_PKG_VERSION"),
        "api": 1,
        "auth": st.token.is_some(),
        "home": st.paths.home,
        // Para la web y la app: cómo se escriben aquí las rutas y qué órdenes proponer.
        "os": std::env::consts::OS,
        "sep": std::path::MAIN_SEPARATOR.to_string(),
        "roots": crate::browse::roots(),
        "commands": crate::browse::commands(),
        // Los modelos que se pueden elegir con `POST /api/v1/sessions/{id}/model`.
        "models": st.models(),
        // La cuenta de este nido en el hub (`{"name","lang"}`), o `null`.
        "account": account,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct BrowseQuery {
    #[serde(default)]
    path: String,
}

/// Las carpetas que hay dentro de una (para elegir dónde abrir una sesión). Solo carpetas y
/// solo sus nombres: nada de ficheros ni de su contenido.
async fn api_browse(State(st): State<Arc<AppState>>, Query(q): Query<BrowseQuery>) -> Response {
    let home = st.paths.home.clone();
    match tokio::task::spawn_blocking(move || crate::browse::list(&home, &q.path)).await {
        Ok(Ok(l)) => Json(l).into_response(),
        Ok(Err(e)) => error(StatusCode::NOT_FOUND, e),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// La vista se rehace de fondo, en español: se traduce al mandarla.
fn accounts_view(mut view: accounts::View) -> Response {
    for a in &mut view.accounts {
        a.problem = a.problem.as_deref().map(tr);
    }
    view.error = view.error.as_deref().map(tr);
    Json(view).into_response()
}

async fn api_accounts(State(st): State<Arc<AppState>>) -> Response {
    accounts_view(st.accounts.view())
}

/// Lo que ven la web y la app de utebo/ia en este equipo: si tiene la clave (nunca la clave) y
/// los modelos.
fn utebo_view(key: bool, models: &[crate::utebo::Model]) -> Response {
    Json(serde_json::json!({ "key": key, "models": models })).into_response()
}

/// Lo mismo tras cambiar la clave, con un aviso (`notice`) si hay sesiones de utebo/ia en marcha
/// en este equipo: siguen con la clave de su arranque hasta que se reinicien.
async fn utebo_changed(st: &AppState, key: bool) -> Response {
    let models = st.utebo.models().await;
    let running = {
        let reg = st.registry.lock().await;
        reg.sessions()
            .iter()
            .filter(|s| s.provider.is_some() && launch::is_alive(&st.paths, &s.id))
            .count()
    };
    let mut v = serde_json::json!({ "key": key, "models": models });
    if running > 0 {
        v["notice"] = tr(&crate::utebo::running_notice(key, running)).into();
    }
    Json(v).into_response()
}

/// `set_key` o `delete_key` (`key`: la nueva; `None`, borrarla), fuera de los hilos de tokio.
/// `Ok(false)`: otra versión más nueva llegó a la vez.
async fn utebo_store(st: &AppState, key: Option<String>) -> std::io::Result<bool> {
    let utebo = st.utebo.clone();
    tokio::task::spawn_blocking(move || {
        let at = utebo.next_at();
        match key {
            Some(k) => utebo.set_key(&k, at),
            None => utebo.delete_key(at),
        }
    })
    .await
    .map_err(std::io::Error::other)?
}

/// `GET /api/v1/utebo`: `{key: bool, models: [{id, name}]}`.
async fn api_utebo(State(st): State<Arc<AppState>>) -> Response {
    let models = st.utebo.models().await;
    utebo_view(st.utebo.has_key(), &models)
}

/// `PUT /api/v1/utebo/key` `{key}`: la comprueba con utebo/ia, la guarda y (con el cambio) se
/// reparte a los demás equipos del grupo. Ningún error la repite.
async fn api_utebo_key(State(st): State<Arc<AppState>>, body: Bytes) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(e) => return bad_body(&e),
    };
    let Some(raw) = body.get("key").and_then(serde_json::Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "falta la clave de utebo/ia");
    };
    let key = match crate::utebo::clean_key(raw) {
        Ok(k) => k,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    match st.utebo.check(&key).await {
        Ok(_) => {}
        Err(crate::utebo::CheckError::Unauthorized) => {
            return error(StatusCode::BAD_REQUEST, crate::utebo::BAD_KEY);
        }
        Err(crate::utebo::CheckError::Other(e)) => {
            return error(
                StatusCode::BAD_GATEWAY,
                format!("no se pudo comprobar la clave de utebo/ia: {e}"),
            );
        }
    }
    match utebo_store(&st, Some(key)).await {
        Ok(true) => utebo_changed(&st, true).await,
        Ok(false) => error(StatusCode::CONFLICT, crate::utebo::CHANGED_MEANWHILE),
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("no se pudo guardar la clave de utebo/ia: {e}"),
        ),
    }
}

/// `DELETE /api/v1/utebo/key`: la quita aquí y (con el cambio) en los demás equipos del grupo.
async fn api_utebo_key_delete(State(st): State<Arc<AppState>>) -> Response {
    match utebo_store(&st, None).await {
        Ok(true) => utebo_changed(&st, false).await,
        Ok(false) => error(StatusCode::CONFLICT, crate::utebo::CHANGED_MEANWHILE),
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("no se pudo quitar la clave de utebo/ia: {e}"),
        ),
    }
}

/// El modelo de una sesión de utebo/ia (`want`, uno de su lista): en marcha, se escribe
/// `/model <id>`; siempre se guarda para el próximo arranque. Parada, solo se guarda.
async fn utebo_model(st: &Arc<AppState>, s: &Session, want: &str) -> Response {
    let known = st.utebo.models().await;
    if !crate::utebo::valid_model(want) || !known.iter().any(|m| m.id == want) {
        return error(StatusCode::BAD_REQUEST, crate::utebo::BAD_MODEL);
    }
    if launch::is_alive(&st.paths, &s.id) {
        let busy = st.views.borrow().sessions.iter().any(|v| {
            v.id == s.id
                && v.claude
                    .as_ref()
                    .is_some_and(|c| c.status.as_deref() == Some("busy"))
        });
        if busy {
            return error(
                StatusCode::CONFLICT,
                "Claude está trabajando: espera a que termine",
            );
        }
        // La ventana de contexto va en su entorno (ver `utebo::session_env`), y `/model` no la
        // cambia: con otra, se reinicia retomando su conversación, ya con el modelo nuevo.
        let old = s
            .provider
            .as_ref()
            .map_or(crate::utebo::DEFAULT_MODEL, |p| p.model());
        let same = crate::utebo::context_for(&st.paths.state, old)
            == crate::utebo::context_for(&st.paths.state, want);
        if !same {
            if let Err(r) = save_utebo_model(st, &s.id, want).await {
                return r;
            }
            let r = api_restart(State(st.clone()), Path(s.id.clone())).await;
            if !r.status().is_success() {
                return r;
            }
            return Json(serde_json::json!({ "ok": true, "model": want, "restarted": true }))
                .into_response();
        }
        let id = want.to_owned();
        let done = typing(st, &s.id, move |_, mut scr| {
            Box::pin(async move { crate::utebo::type_model(&mut scr, &id).await })
        })
        .await;
        if let Err(r) = done {
            return r;
        }
    }
    if let Err(r) = save_utebo_model(st, &s.id, want).await {
        return r;
    }
    Json(serde_json::json!({ "ok": true, "model": want })).into_response()
}

/// Apunta `model` como el de la sesión de utebo/ia `id` (para su próximo arranque).
async fn save_utebo_model(st: &AppState, id: &str, model: &str) -> Result<(), Response> {
    let model = model.to_owned();
    let res = st.registry.lock().await.update(id, |x| {
        if x.provider.is_some() {
            x.provider = Some(crate::utebo::Provider::Utebo { model });
        }
    });
    if let Err(e) = res {
        return Err(registry_error(e));
    }
    st.refresh.notify_one();
    Ok(())
}

#[derive(Deserialize)]
struct AutoReq {
    enabled: bool,
}

/// Enciende o apaga el cambio automático de cuenta de este equipo; devuelve las cuentas.
async fn api_accounts_auto(State(st): State<Arc<AppState>>, Json(req): Json<AutoReq>) -> Response {
    match st.accounts.set_auto(req.enabled).await {
        Ok(v) => accounts_view(v),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
struct LoginStartReq {
    /// Para volver a entrar en una cuenta: su correo (la página de Claude ya lo trae puesto).
    #[serde(default)]
    email: Option<String>,
}

/// Empieza a entrar en una cuenta de Claude: el enlace que hay que abrir (en cualquier
/// navegador) y el estado para acabar con el código que enseñe la página.
async fn api_login_start(
    State(st): State<Arc<AppState>>,
    body: Option<Json<LoginStartReq>>,
) -> Response {
    let hint = body
        .and_then(|Json(b)| b.email)
        .filter(|e| accounts::valid_target(e));
    let (url, state) = st.accounts.login_start(hint.as_deref());
    Json(serde_json::json!({ "url": url, "state": state })).into_response()
}

#[derive(Deserialize)]
struct LoginFinishReq {
    #[serde(default)]
    state: Option<String>,
    code: String,
}

async fn api_login_finish(
    State(st): State<Arc<AppState>>,
    Json(req): Json<LoginFinishReq>,
) -> Response {
    match st
        .accounts
        .login_finish(req.state.as_deref(), &req.code)
        .await
    {
        Ok(r) => Json(r).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

async fn api_remove_account(State(st): State<Arc<AppState>>, Path(number): Path<u32>) -> Response {
    match st.accounts.remove(number).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

/// Cómo va la conexión con el hub (su error, en el idioma de la petición).
fn hub_status(st: &AppState) -> hub::HubStatus {
    let mut s = st.hub.status.borrow().clone();
    s.error = s.error.as_deref().map(tr);
    s
}

async fn api_hub(State(st): State<Arc<AppState>>) -> Response {
    Json(hub_status(&st)).into_response()
}

#[derive(Deserialize)]
struct HubReq {
    url: Option<String>,
    #[serde(default)]
    address: Option<String>,
}

/// Pone (o quita, con `url: null`) el hub y reconecta.
async fn api_set_hub(State(st): State<Arc<AppState>>, Json(req): Json<HubReq>) -> Response {
    match st.hub.set_url(req.url, req.address) {
        Ok(()) => Json(hub_status(&st)).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

async fn api_push_test(State(st): State<Arc<AppState>>) -> Response {
    let badge = attention(&st.views.borrow().sessions);
    let failed: Vec<String> = st
        .push_all("nido", "Aviso de prueba", "", badge, Urgency::Normal)
        .await
        .iter()
        .map(|f| tr(f))
        .collect();
    let phones = st
        .phones
        .lock()
        .expect("teléfonos")
        .list()
        .iter()
        .filter(|p| p.handle.is_some())
        .count();
    Json(serde_json::json!({ "phones": phones, "failed": failed })).into_response()
}

/// `POST /api/v1/voice/token`: un token de corta vida para que la web o la app hablen con el
/// modelo de voz directamente (el audio no pasa por nido ni por el hub). Lo da el hub; solo lo
/// pide un dispositivo emparejado, no el token de este equipo, para que cada pedido sea de
/// alguien.
async fn api_voice_token(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !paired_device(&st, &headers) {
        return error(
            StatusCode::FORBIDDEN,
            "solo un teléfono o una web emparejados pueden llamar",
        );
    }
    match st.hub.voice_token().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => {
            let status = match e {
                hub::VoiceError::NoHub => StatusCode::SERVICE_UNAVAILABLE,
                hub::VoiceError::NotOffered => StatusCode::NOT_IMPLEMENTED,
                hub::VoiceError::Limit => StatusCode::TOO_MANY_REQUESTS,
                hub::VoiceError::Other(_) => StatusCode::BAD_GATEWAY,
            };
            error(status, e.message())
        }
    }
}

/// `POST /api/v1/hub/session`: un vale de un solo uso (`{"grant","expires"}`) para que la web
/// entre en la cuenta de este nido en el hub, que lo canjea allí por su cookie. Lo pide nido al
/// hub a nombre del dispositivo que llama (su id aquí), para que el hub borre sus sesiones
/// cuando se quite; por eso solo lo pide un dispositivo emparejado, no el token de este equipo.
async fn api_hub_session(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let Some(device) = paired_device_id(&st, &headers) else {
        return error(
            StatusCode::FORBIDDEN,
            "solo un teléfono o una web emparejados pueden pedir una sesión del hub",
        );
    };
    match st.hub.hub_session(Some(&device)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => {
            let status = match e {
                hub::SessionError::NoHub => StatusCode::SERVICE_UNAVAILABLE,
                hub::SessionError::NotOffered => StatusCode::NOT_IMPLEMENTED,
                hub::SessionError::Limit => StatusCode::TOO_MANY_REQUESTS,
                hub::SessionError::Hub(_) => StatusCode::BAD_GATEWAY,
            };
            error(status, e.message())
        }
    }
}

const BOARD_KEYS_DENIED: &str =
    "solo un teléfono o una web emparejados pueden pedir las claves del tablero";
const BOARD_KEY_UNSAVED: &str = "no se pudo guardar la clave del tablero; prueba otra vez";
const BOARD_KEY_NONE: &str =
    "el llavero del tablero no tiene ninguna clave activa; prueba otra vez";
const BOARD_KIDS_UNSAVED: &str =
    "no se pudo apuntar qué claves del tablero tiene este dispositivo; prueba otra vez";

/// Que el llavero del tablero tenga clave actual: si no hay ninguna activa, crea la primera.
/// Crearla guarda en el disco (con fsync): fuera del runtime, y solo si hace falta. Si no se
/// pudo guardar, el mensaje del error (503). Lo usan `GET /api/v1/board/keys` y las
/// herramientas del MCP que escriben en el tablero (`board_tools`).
pub(crate) async fn ensure_board_key(st: &Arc<AppState>) -> Result<(), &'static str> {
    if st.group.board_keys().current().is_some() {
        return Ok(());
    }
    let st = st.clone();
    match tokio::task::spawn_blocking(move || st.group.ensure_board_key()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            eprintln!("nido: no se pudo guardar la clave del tablero: {e}");
            Err(BOARD_KEY_UNSAVED)
        }
        Err(e) => {
            eprintln!("nido: falló la tarea que crea la clave del tablero: {e}");
            Err(BOARD_KEY_UNSAVED)
        }
    }
}

/// Una clave del llavero tal como la recibe un dispositivo. Sin `Debug`: lleva el secreto.
#[derive(Serialize)]
struct DeviceBoardKey {
    kid: String,
    /// Los 32 bytes, en base64 estándar con relleno (como van en el llavero).
    key: String,
    retired: bool,
}

/// Lo que recibe un dispositivo de `GET /api/v1/board/keys`. Sin `Debug`: lleva los secretos.
#[derive(Serialize)]
struct DeviceKeyring {
    current: String,
    keys: Vec<DeviceBoardKey>,
}

impl DeviceKeyring {
    /// Los `kid` de las activas que lleva: lo que se apunta en su `Phone` (`board_kids`).
    fn active_kids(&self) -> Vec<String> {
        self.keys
            .iter()
            .filter(|k| !k.retired)
            .map(|k| k.kid.clone())
            .collect()
    }
}

/// Por qué no se le da el llavero a un dispositivo.
#[derive(Debug, PartialEq)]
enum KeysRefused {
    /// El grupo ya no lo conoce (o nunca lo conoció).
    NotInGroup,
    /// No hay clave activa.
    NoKey,
}

/// El llavero para el dispositivo de clave `device_key`, de una instantánea del grupo: se decide
/// y se contesta con la misma. Van las claves que siguen en el llavero (`Keyring::of`: activas y
/// retiradas, que tienen secreto; las lápidas no), por `kid`, y la actual.
///
/// El invariante: en una instantánea en la que el dispositivo sigue vivo, ninguna clave es
/// posterior a una baja suya que este nido conozca, porque la baja y su rotación van en un solo
/// cambio (`remove_device_rotating`). Lo que no cubre es una baja que este nido aún no conoce
/// (hecha en otro equipo): eso lo arregla `apply_group` al enterarse, con `board_kids`.
fn board_keys_for(
    snapshot: &crate::group::State,
    device_key: &str,
) -> Result<DeviceKeyring, KeysRefused> {
    if snapshot.device(device_key).is_none() {
        return Err(KeysRefused::NotInGroup);
    }
    let ring = crate::group::Keyring::of(snapshot);
    let current = ring.current().ok_or(KeysRefused::NoKey)?.kid.clone();
    let keys = ring
        .keys
        .into_iter()
        .map(|k| DeviceBoardKey {
            retired: k.retired.is_some(),
            kid: k.kid,
            key: k.key,
        })
        .collect();
    Ok(DeviceKeyring { current, keys })
}

/// `GET /api/v1/board/keys`: el llavero del tablero para la web y la app, que cifran y descifran
/// el tablero ellas mismas: `{"current": "<kid>", "keys": [{"kid", "key", "retired"}]}`
/// (`board_keys_for`). Si no hay ninguna activa, la crea, y solo la da si quedó guardada (503 si
/// no).
///
/// Solo para un dispositivo emparejado que el grupo sigue conociendo: uno quitado desde otro
/// equipo conserva su token en `phones` hasta que aquí corre `apply_group`, y en ese rato no
/// tiene que llevarse ninguna clave. Se mira antes de crear la clave (un 403 no crea nada) y otra
/// vez con la instantánea con la que se contesta.
///
/// Lo que esto no ve es una baja hecha en otro equipo que aquí aún no ha llegado: el dispositivo
/// se lleva la clave actual (o la primera, que se crea aquí), posterior a su baja, y
/// `rotation_due` ya no rotaría al llegar la baja. Por eso se apuntan en su `Phone` los `kid` de
/// las activas que se le dan (`board_kids`), antes de contestar y en el disco (503 si no se
/// puede), y `apply_group`, al quitarlo, rota si la actual está entre ellas. Si lo acaban de
/// quitar de `phones` entre medias, 403.
///
/// La respuesta lleva `Cache-Control: no-store`, y no se registra.
async fn api_board_keys(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let device = crate::auth::bearer(&headers).and_then(|t| {
        st.phones
            .lock()
            .expect("teléfonos")
            .by_token(t)
            .map(|p| (p.id.clone(), p.key.clone()))
    });
    let Some((device_id, device_key)) =
        device.filter(|(_, k)| st.group.snapshot().device(k).is_some())
    else {
        return error(StatusCode::FORBIDDEN, BOARD_KEYS_DENIED);
    };
    if let Err(msg) = ensure_board_key(&st).await {
        return error(StatusCode::SERVICE_UNAVAILABLE, msg);
    }
    let ring = match board_keys_for(&st.group.snapshot(), &device_key) {
        Ok(r) => r,
        Err(KeysRefused::NotInGroup) => return error(StatusCode::FORBIDDEN, BOARD_KEYS_DENIED),
        Err(KeysRefused::NoKey) => return error(StatusCode::SERVICE_UNAVAILABLE, BOARD_KEY_NONE),
    };
    // Lo que ya está retirado o borrado no puede volver a ser la actual: se poda de lo apuntado.
    let dead: Vec<String> = st
        .group
        .snapshot()
        .keys
        .iter()
        .filter(|k| k.removed || k.retired.is_some())
        .map(|k| k.kid.clone())
        .collect();
    let noted =
        st.phones
            .lock()
            .expect("teléfonos")
            .note_board_kids(&device_id, ring.active_kids(), &dead);
    match noted {
        Ok(true) => {}
        Ok(false) => return error(StatusCode::FORBIDDEN, BOARD_KEYS_DENIED),
        Err(e) => {
            eprintln!("nido: no se pudo apuntar qué claves del tablero tiene un dispositivo: {e}");
            return error(StatusCode::SERVICE_UNAVAILABLE, BOARD_KIDS_UNSAVED);
        }
    }
    ([(header::CACHE_CONTROL, "no-store")], Json(ring)).into_response()
}

/// Si pide un dispositivo emparejado (con su token), no el token de este equipo.
fn paired_device(st: &AppState, headers: &axum::http::HeaderMap) -> bool {
    paired_device_id(st, headers).is_some()
}

/// El id del dispositivo emparejado que pide (por su token); `None` con el token de este equipo.
fn paired_device_id(st: &AppState, headers: &axum::http::HeaderMap) -> Option<String> {
    crate::auth::bearer(headers).and_then(|t| st.phones.lock().expect("teléfonos").id_by_token(t))
}

/// La memoria de la voz es de quien habla: solo de los dispositivos emparejados.
const MEMORY_DENIED: &str =
    "solo un teléfono o una web emparejados pueden usar la memoria de la voz";
const NO_SUCH_NOTE: &str = "no hay esa nota";
/// Lo más que cabe en una petición de la memoria: un texto de llamada (4000 caracteres, hasta
/// 4 bytes cada uno, o 6 escapado en JSON) y algo más; lo demás, 413 sin leerlo entero.
const MEMORY_BODY: usize = 64 * 1024;
const BAD_CALL_KIND: &str = "kind tiene que ser «resumen» o «bitácora»";

/// El código HTTP de un error de la memoria de la voz.
fn memory_status(e: &crate::voice_memory::MemoryError) -> StatusCode {
    use crate::voice_memory::MemoryError as E;
    match e {
        E::EmptyNote | E::EmptyText | E::BadCallId => StatusCode::BAD_REQUEST,
        E::Full => StatusCode::CONFLICT,
        E::Read(_) | E::Save(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Una operación de la memoria de la voz, que lee y escribe su fichero: fuera del runtime. El
/// error se traduce aquí, en la tarea de la petición (la de `spawn_blocking` no sabe el idioma).
async fn with_memory<T: Send + 'static>(
    st: &Arc<AppState>,
    f: impl FnOnce(&crate::voice_memory::VoiceMemory) -> Result<T, crate::voice_memory::MemoryError>
    + Send
    + 'static,
) -> Result<T, Response> {
    let memory = st.voice_memory.clone();
    match tokio::task::spawn_blocking(move || f(&memory)).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(error(memory_status(&e), e.to_string())),
        Err(e) => Err(error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

/// `GET /api/v1/voice/memory`: `{notes, calls}` (ver `voice_memory::Snapshot`).
async fn api_voice_memory(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !paired_device(&st, &headers) {
        return error(StatusCode::FORBIDDEN, MEMORY_DENIED);
    }
    match with_memory(&st, |m| m.get()).await {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(r) => r,
    }
}

/// `DELETE /api/v1/voice/memory`: la olvida entera (204), aquí y, al juntar, en los demás equipos
/// del grupo (ver `VoiceMemory::forget_all`).
async fn api_voice_memory_forget(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !paired_device(&st, &headers) {
        return error(StatusCode::FORBIDDEN, MEMORY_DENIED);
    }
    match with_memory(&st, |m| m.forget_all()).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct NoteReq {
    text: String,
}

/// `POST /api/v1/voice/memory/notes` `{text}`: `{id}`; con las notas llenas, 409.
async fn api_voice_note_add(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    if !paired_device(&st, &headers) {
        return error(StatusCode::FORBIDDEN, MEMORY_DENIED);
    }
    let req: NoteReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return bad_body(&e),
    };
    match with_memory(&st, move |m| m.add_note(&req.text)).await {
        Ok(id) => Json(serde_json::json!({ "id": id })).into_response(),
        Err(r) => r,
    }
}

/// `DELETE /api/v1/voice/memory/notes/{id}`: 204, o 404 si no hay esa nota (tampoco si el id no
/// es un número: no hay ninguna así).
async fn api_voice_note_delete(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !paired_device(&st, &headers) {
        return error(StatusCode::FORBIDDEN, MEMORY_DENIED);
    }
    let Ok(id) = id.parse::<u64>() else {
        return error(StatusCode::NOT_FOUND, NO_SUCH_NOTE);
    };
    match with_memory(&st, move |m| m.delete_note(id)).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, NO_SUCH_NOTE),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct CallReq {
    id: String,
    kind: String,
    text: String,
}

/// `POST /api/v1/voice/memory/calls` `{id, kind, text}`: guarda el resumen o la bitácora de una
/// llamada (204).
async fn api_voice_call_put(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    use crate::voice_memory::CallKind;
    if !paired_device(&st, &headers) {
        return error(StatusCode::FORBIDDEN, MEMORY_DENIED);
    }
    let req: CallReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return bad_body(&e),
    };
    // Como en el fichero: «resumen» o «bitácora» (también sin tilde).
    let Ok(kind) = serde_json::from_value::<CallKind>(serde_json::Value::String(req.kind)) else {
        return error(StatusCode::BAD_REQUEST, BAD_CALL_KIND);
    };
    match with_memory(&st, move |m| m.put_call(&req.id, kind, &req.text)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(r) => r,
    }
}

/// Crea, si falta, la carpeta vacía de «consultas» (`Paths::consultas`, 0700) y devuelve su ruta
/// absoluta. Lo que ya esté ahí y no sea una carpeta (un fichero, o un enlace, aunque lleve a
/// una carpeta) es un error y se queda como está: con un enlace a `~`, Claude leería lo de
/// fuera. El Claude que se lance en ella va aislado (ver `launch::holder_config`).
fn consultas_dir(paths: &Paths) -> std::io::Result<PathBuf> {
    let dir = paths.consultas();
    crate::sys::create_private_dir_all(&dir)?;
    if !std::fs::symlink_metadata(&dir)?.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} no es una carpeta",
            dir.display()
        )));
    }
    Ok(dir)
}

/// `POST /api/v1/voice/consultas`: `{cwd}`, la carpeta vacía donde trabaja la sesión de Claude
/// «consultas» de la voz, para que no lea lo que hay en `~` y se lo pase al modelo de voz. Es
/// siempre la misma (no se elige) y se crea si falta.
async fn api_voice_consultas(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !paired_device(&st, &headers) {
        return error(StatusCode::FORBIDDEN, MEMORY_DENIED);
    }
    let paths = st.paths.clone();
    match tokio::task::spawn_blocking(move || consultas_dir(&paths)).await {
        Ok(Ok(dir)) => Json(serde_json::json!({ "cwd": dir })).into_response(),
        Ok(Err(e)) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("no se pudo preparar la carpeta de consultas: {e}"),
        ),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct SwitchReq {
    account: String,
}

async fn api_switch_account(
    State(st): State<Arc<AppState>>,
    Json(req): Json<SwitchReq>,
) -> Response {
    let target = req.account.trim();
    if !accounts::valid_target(target) {
        return error(StatusCode::BAD_REQUEST, "cuenta no válida");
    }
    match st.accounts.switch(target).await {
        Ok(mut r) => {
            // Las sesiones paradas por el límite de la cuenta anterior siguen con la nueva.
            let resumed = if r.switched {
                resume_limited(&st).await
            } else {
                Vec::new()
            };
            r.message = r.message.as_deref().map(tr);
            r.warnings = r.warnings.iter().map(|w| tr(w)).collect();
            let mut v = serde_json::to_value(&r).unwrap_or_default();
            v["resumed"] = resumed.into();
            Json(v).into_response()
        }
        Err(e) => error(StatusCode::BAD_GATEWAY, e),
    }
}

/// Las sesiones de Claude que van con la cuenta por defecto y se quedaron paradas por el límite
/// (lo dice su transcripción, o el aviso en pantalla): quitar el aviso y decirles que sigan.
/// Devuelve sus nombres.
async fn resume_limited(st: &AppState) -> Vec<String> {
    let sessions = st.views.borrow().sessions.clone();
    let mut resumed = Vec::new();
    for s in sessions {
        let Some(c) = &s.claude else { continue };
        if !s.alive || !c.running || c.account.is_some() {
            continue;
        }
        // Solo las de la cuenta por defecto (sin perfil de cswap aparte), como los avisos.
        let link = st
            .registry
            .lock()
            .await
            .get(&s.id)
            .and_then(|x| claude_account(x, &st.paths.home));
        let Some(path) = link.and_then(|l| {
            let config = l
                .config_dir
                .clone()
                .unwrap_or_else(|| claude::default_config_dir(&st.paths.home));
            crate::transcript::find(&config, &l.session_id)
        }) else {
            continue;
        };
        if !crate::transcript::stopped_by_limit(&path) {
            continue;
        }
        let hello = Hello {
            role: Role::Viewer,
            cols: 80,
            rows: 24,
        };
        let Ok(stream) = holder_connect(st, &s.id, hello).await else {
            continue;
        };
        let (rd, wr) = crate::ipc::split(stream);
        let mut scr = prompt::Screen::new(rd, wr);
        let _one = st.turn(&s.id).await;
        // Entretanto puede haber seguido (alguien le ha escrito, u otro la ha retomado): solo si
        // sigue parada por el límite, como en `resume_other_account`.
        let still = tokio::task::spawn_blocking(move || crate::transcript::stopped_by_limit(&path))
            .await
            .unwrap_or(false);
        match prompt::resume_after_limit(&mut scr, still).await {
            Ok(r) => {
                if r.other_account {
                    eprintln!("{}", other_account_said(&s.name));
                }
                if r.resumed {
                    // Ya retomada: si esperaba cupo (`wait_quota`), no se la despierta otra vez.
                    st.quota_waits.forget(&s.id);
                    resumed.push(s.name.clone());
                }
            }
            Err(e) => eprintln!("nido: {} no se pudo retomar tras el límite: {e}", s.name),
        }
    }
    if !resumed.is_empty() {
        st.accounts.resumed().await;
    }
    resumed
}

async fn api_list(State(st): State<Arc<AppState>>) -> Response {
    st.scan().await;
    Json(st.views.borrow().sessions.clone()).into_response()
}

#[derive(Deserialize)]
struct CreateRequest {
    name: String,
    cwd: Option<PathBuf>,
    /// Orden y argumentos; vacía o ausente: Claude.
    #[serde(default)]
    command: Vec<String>,
    #[serde(default = "yes")]
    autostart: bool,
    /// Retomar una conversación que ya existe (importar desde tmux).
    claude_session_id: Option<String>,
    /// Su `CLAUDE_CONFIG_DIR` (perfil de cswap), si no es `~/.claude`.
    config_dir: Option<PathBuf>,
    /// Carpeta lógica (vacía o ausente: ninguna).
    folder: Option<String>,
    /// Arrancarla ya (por defecto) o solo registrarla.
    #[serde(default = "yes")]
    start: bool,
    /// Una sesión de Claude con utebo/ia (`{kind: "utebo", model}`; sin modelo, el de por
    /// defecto) en vez de con la cuenta de Claude.
    provider: Option<ProviderRequest>,
}

#[derive(Deserialize)]
struct ProviderRequest {
    kind: String,
    model: Option<String>,
}

fn yes() -> bool {
    true
}

/// Un uuid v4 para `claude --session-id`.
pub(crate) fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("sin aleatoriedad del sistema");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// «~» es la carpeta de inicio de este equipo (cada uno del grupo tiene la suya).
pub(crate) fn expand_home(home: &std::path::Path, cwd: Option<PathBuf>) -> PathBuf {
    match cwd {
        Some(c) if c == std::path::Path::new("~") => home.to_owned(),
        Some(c) => match c.strip_prefix("~") {
            Ok(rest) => home.join(rest),
            Err(_) => c,
        },
        None => home.to_owned(),
    }
}

#[derive(Deserialize)]
struct ConversationsQuery {
    cwd: Option<PathBuf>,
}

/// Las conversaciones de Claude guardadas en una carpeta, para retomar una en una sesión nueva.
/// Cada una dice en qué sesión de nido está ya, si está en alguna.
async fn api_conversations(
    State(st): State<Arc<AppState>>,
    Query(q): Query<ConversationsQuery>,
) -> Response {
    let cwd = expand_home(&st.paths.home, q.cwd);
    let dir = crate::transcript::project_dir(&claude::default_config_dir(&st.paths.home), &cwd);
    let list = tokio::task::spawn_blocking(move || crate::transcript::conversations(&dir, 30))
        .await
        .unwrap_or_default();
    let by_sid: std::collections::HashMap<String, String> = st
        .registry
        .lock()
        .await
        .sessions()
        .iter()
        .filter_map(|s| Some((s.claude.as_ref()?.session_id.clone(), s.name.clone())))
        .collect();
    let out: Vec<serde_json::Value> = list
        .into_iter()
        .map(|c| {
            let mut v = serde_json::to_value(&c).unwrap_or_default();
            v["session"] = by_sid.get(&c.id).cloned().into();
            v
        })
        .collect();
    Json(serde_json::json!({ "cwd": cwd, "conversations": out })).into_response()
}

async fn api_create(State(st): State<Arc<AppState>>, Json(req): Json<CreateRequest>) -> Response {
    let cwd = expand_home(&st.paths.home, req.cwd);
    if !cwd.is_dir() {
        return error(
            StatusCode::BAD_REQUEST,
            format!("no existe la carpeta {}", cwd.display()),
        );
    }
    let provider = match req.provider {
        None => None,
        Some(p) if p.kind == "utebo" => {
            let model = p
                .model
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| crate::utebo::DEFAULT_MODEL.to_owned());
            if !crate::utebo::valid_model(&model) {
                return error(StatusCode::BAD_REQUEST, crate::utebo::BAD_MODEL);
            }
            // Si se sabe qué modelos tiene utebo/ia, uno de ellos.
            if st
                .utebo
                .listed_models()
                .is_some_and(|l| !l.iter().any(|m| m.id == model))
            {
                return error(StatusCode::BAD_REQUEST, crate::utebo::BAD_MODEL);
            }
            // Solo un Claude nuevo: su conversación vive en `~/.claude-ia`.
            if !req.command.is_empty() || req.claude_session_id.is_some() {
                return error(
                    StatusCode::BAD_REQUEST,
                    "una sesión de utebo/ia es siempre un Claude nuevo",
                );
            }
            if !st.utebo.has_key() {
                return error(StatusCode::CONFLICT, crate::utebo::MISSING_KEY);
            }
            Some(crate::utebo::Provider::Utebo { model })
        }
        Some(p) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("proveedor desconocido: «{}»", p.kind),
            );
        }
    };
    let (argv, claude) = if let Some(sid) = req.claude_session_id {
        // Una conversación existente: el guardián la retoma (`claude --resume`).
        let link = ClaudeLink {
            session_id: sid,
            config_dir: req.config_dir,
            account: None,
            inside_shell: false,
        };
        (vec!["claude".to_owned()], Some(link))
    } else if req.command.is_empty() {
        let sid = uuid_v4();
        let argv = claude::new_argv(&req.name, &sid);
        let link = ClaudeLink {
            session_id: sid,
            config_dir: provider
                .as_ref()
                .map(|_| crate::utebo::config_dir(&st.paths.home)),
            account: None,
            inside_shell: false,
        };
        (argv, Some(link))
    } else {
        (req.command, None)
    };
    let session = Session {
        id: new_id(),
        name: req.name,
        cwd,
        argv,
        env: vec![],
        autostart: req.autostart,
        created: now(),
        claude,
        folder: req
            .folder
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty()),
        finished: 0,
        stopped: 0,
        seen: 0,
        opened_by: None,
        alerts: vec![],
        provider,
        privileged: false,
        browser: None,
    };
    // Su configuración de Claude, con el MCP de nido (su channel lo necesita registrado allí).
    if session.provider.is_some() {
        wait_utebo_mcp(&st).await;
    }
    let created = match st.registry.lock().await.add(session) {
        Ok(s) => s,
        Err(e) => return registry_error(e),
    };
    if req.start {
        let hold = st.launching(&created.id);
        if let Err(e) = launch::start(&st.paths, st.launcher, &created.id, None) {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("no se pudo arrancar: {e}"),
            );
        }
        wait_alive(&st, &created.id).await;
        st.launched(&created.id, hold);
    }
    st.refresh.notify_one();
    (StatusCode::CREATED, Json(created)).into_response()
}

pub(crate) async fn wait_alive(st: &AppState, id: &str) -> bool {
    let until = tokio::time::Instant::now() + ALIVE_WAIT;
    while tokio::time::Instant::now() < until {
        if launch::is_alive(&st.paths, id) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    launch::is_alive(&st.paths, id)
}

pub(crate) async fn find_session(st: &AppState, key: &str) -> Result<Session, Response> {
    st.registry.lock().await.find(key).cloned().ok_or_else(|| {
        error(
            StatusCode::NOT_FOUND,
            format!("no hay ninguna sesión {key:?}"),
        )
    })
}

#[derive(Deserialize, Default)]
pub(crate) struct UpdateRequest {
    pub name: Option<String>,
    pub autostart: Option<bool>,
    /// Carpeta lógica; cadena vacía para sacarla de su carpeta.
    pub folder: Option<String>,
}

async fn api_update(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<UpdateRequest>,
) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match update_session(&st, &s.id, req).await {
        Ok(s) => Json(s).into_response(),
        Err(e) => registry_error(e),
    }
}

/// Cambia el nombre, el arranque automático o la carpeta de la sesión `id` (lo que venga en
/// `req`) y publica la vista de las sesiones. Lo que vale lo dice el registro (`Registry::update`):
/// un nombre válido, que no sea «nido» y que no tenga otra sesión. Lo usan `PATCH
/// /api/v1/sessions/{id}` y la herramienta `rename`.
pub(crate) async fn update_session(
    st: &AppState,
    id: &str,
    req: UpdateRequest,
) -> Result<Session, RegistryError> {
    let res = st.registry.lock().await.update(id, |x| {
        if let Some(n) = req.name {
            x.name = n;
        }
        if let Some(a) = req.autostart {
            x.autostart = a;
        }
        if let Some(f) = req.folder {
            let f = f.trim().to_owned();
            x.folder = (!f.is_empty()).then_some(f);
        }
    });
    st.refresh.notify_one();
    res
}

#[derive(Deserialize)]
struct RenameFolder {
    from: String,
    /// Vacío: las sesiones se quedan sin carpeta.
    to: String,
}

/// Renombra una carpeta: cambia la de todas sus sesiones.
async fn api_rename_folder(
    State(st): State<Arc<AppState>>,
    Json(req): Json<RenameFolder>,
) -> Response {
    let res = st.registry.lock().await.rename_folder(&req.from, &req.to);
    st.refresh.notify_one();
    match res {
        Ok(n) => Json(serde_json::json!({ "ok": true, "sessions": n })).into_response(),
        Err(e) => registry_error(e),
    }
}

#[derive(Deserialize)]
struct SessionOrder {
    ids: Vec<String>,
}

/// Nuevo orden de las sesiones (las que no vengan, detrás como estaban).
async fn api_order_sessions(
    State(st): State<Arc<AppState>>,
    Json(req): Json<SessionOrder>,
) -> Response {
    let res = st.registry.lock().await.reorder(&req.ids);
    st.refresh.notify_one();
    match res {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => registry_error(e),
    }
}

#[derive(Deserialize)]
struct FolderOrder {
    folders: Vec<String>,
}

async fn api_order_folders(
    State(st): State<Arc<AppState>>,
    Json(req): Json<FolderOrder>,
) -> Response {
    let res = st.registry.lock().await.set_folder_order(req.folders);
    st.refresh.notify_one();
    match res {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => registry_error(e),
    }
}

/// Para la sesión `id` y espera a que termine. Devuelve los avisos de lo que no salió del todo
/// bien (en español, para `tr`), que se dicen en la respuesta.
pub(crate) async fn stop_and_wait(st: &AppState, id: &str) -> Vec<String> {
    // Una a la vez: dos a la vez se pisarían la conversación fijada (`StopPin`) y pararían dos
    // veces su trabajo. La segunda espera a la primera, y ya la encuentra parada.
    let lock = st
        .stop_locks
        .lock()
        .expect("paradas")
        .entry(id.to_owned())
        .or_default()
        .clone();
    let _one = lock.lock().await;
    // Lo que le llegue a su `nido mcp` mientras se muere se perdería.
    st.inbox.stopped(id);
    let mut warnings = Vec::new();
    // Antes que nada, el demonio de Claude Code, si sigue en la sesión (normalmente ya lo sacó el
    // escaneo): parar su trabajo puede hacer que acabe su Claude, y con él la unidad.
    warnings.extend(move_daemon(st, id).await);
    let mut pin = stop_parked_job(st, id, &mut warnings).await;
    // Desde aquí el guardián se para aunque se cancele la petición (`spawn_blocking` sigue): la
    // marca se queda hasta que el escaneo lo vea ido.
    if let Some(p) = pin.as_mut() {
        p.commit();
    }
    // Bloquea un momento (en Windows espera a que el guardián recoja la orden): fuera del hilo
    // de tokio.
    let (paths, launcher, sid) = (st.paths.clone(), st.launcher, id.to_owned());
    let _ = tokio::task::spawn_blocking(move || launch::stop(&paths, launcher, &sid)).await;
    // Hasta que el proceso termine del todo, no solo hasta que deje el socket.
    let until = tokio::time::Instant::now() + HOLDER_STOP_WAIT;
    while tokio::time::Instant::now() < until {
        if !launch::is_alive(&st.paths, id) && !launch::holder_running(&st.paths, id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(pin);
    warnings
}

/// Con systemd, saca de la sesión `id` el demonio de Claude Code (ver
/// `launch::move_daemon_out`). El aviso, si no se pudo: la sesión se para igual.
async fn move_daemon(st: &AppState, id: &str) -> Option<String> {
    #[cfg(target_os = "linux")]
    if st.launcher == launch::Launcher::Systemd {
        let (paths, sid) = (st.paths.clone(), id.to_owned());
        let moved = tokio::task::spawn_blocking(move || launch::move_daemon_out(&paths, &sid))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
        match moved {
            Ok(0) => {}
            Ok(n) => {
                eprintln!("nido: {id}: el demonio de Claude Code ({n} procesos) sale de la sesión")
            }
            Err(e) => {
                let w = format!(
                    "no se pudo sacar de la sesión el demonio de Claude Code ({e}): al pararla se \
                     paran también los trabajos en segundo plano de las demás sesiones"
                );
                eprintln!("nido: {id}: {w}");
                return Some(w);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (st, id);
    None
}

/// La respuesta de parar (o reiniciar, o borrar) con sus avisos, si los hubo (`warning`).
pub(crate) fn warned(mut v: serde_json::Value, warnings: &[String]) -> serde_json::Value {
    if !warnings.is_empty() {
        let text: Vec<String> = warnings.iter().map(|w| tr(w)).collect();
        v["warning"] = text.join("; ").into();
    }
    v
}

/// Antes de parar la sesión `id`: si su Claude pasó la conversación a un trabajo en segundo
/// plano de Claude Code, el registro se queda con la del trabajo (para retomarla, también tras
/// reiniciar el equipo) y el escaneo no la cambia hasta acabar de parar (`stopping`: el visor,
/// al irse el trabajo, podría volver a decir la de antes). Y el trabajo, si sigue vivo, se para
/// (`claude stop`): puede no colgar de la sesión, y se quedaría trabajando con la conversación
/// que se retomará. Con la marca puesta, su guardia.
async fn stop_parked_job<'a>(
    st: &'a AppState,
    id: &str,
    warnings: &mut Vec<String>,
) -> Option<PinGuard<'a>> {
    let (paths, sid) = (st.paths.clone(), id.to_owned());
    let found = tokio::task::spawn_blocking(move || {
        let holder = u32::try_from(launch::holder_pid(&paths, &sid)?).ok()?;
        Some((
            holder,
            claude::find_claude(&Procfs::default(), holder, &paths.home)?,
        ))
    })
    .await
    .ok()
    .flatten();
    let (holder, f, job) = found.and_then(|(h, f)| f.parked.clone().map(|j| (h, f, j)))?;
    let guard = PinGuard {
        st,
        id: id.to_owned(),
        committed: false,
    };
    {
        let mut reg = st.registry.lock().await;
        st.stopping.lock().expect("parando").insert(
            id.to_owned(),
            StopPin {
                holder,
                released: false,
            },
        );
        if let Some(s) = reg.get(id).cloned() {
            let link = fresh_link(&s, &f);
            if s.claude.as_ref() != Some(&link)
                && let Err(e) = reg.update(id, |x| x.claude = Some(link))
            {
                eprintln!("nido: no se pudo guardar la conversación de {id}: {e}");
            }
        }
    }
    if job.process.is_some() {
        let paths = st.paths.clone();
        let (config, name, job_id) = (f.config_dir.clone(), id.to_owned(), job.id.clone());
        let done =
            tokio::task::spawn_blocking(move || stop_live_job(&paths, config.as_deref(), &job))
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
        if let Err(e) = done {
            let w = format!(
                "no se pudo parar el trabajo en segundo plano {job_id} de Claude Code ({e}): sigue \
                 en marcha, y su conversación no se retomará mientras siga"
            );
            eprintln!("nido: {name}: {w}");
            warnings.push(w);
        }
    }
    Some(guard)
}

/// Antes de arrancar la sesión `id`: si un trabajo en segundo plano de Claude Code sigue vivo con
/// su conversación (su demonio no cuelga de la sesión, o lo relanzó), se para primero: retomarla
/// a la vez dejaría dos Claude con la misma. Si no se puede parar, no se arranca.
pub(crate) async fn stop_running_job(st: &AppState, id: &str) -> std::io::Result<()> {
    let Some(link) = st
        .registry
        .lock()
        .await
        .get(id)
        .and_then(|s| s.claude.clone())
    else {
        return Ok(());
    };
    let paths = st.paths.clone();
    tokio::task::spawn_blocking(move || {
        let dir = link
            .config_dir
            .clone()
            .unwrap_or_else(|| claude::default_config_dir(&paths.home));
        let Some(job) = claude::running_job(&Procfs::default(), &dir, &link.session_id) else {
            return Ok(());
        };
        eprintln!(
            "nido: la conversación {} sigue en el trabajo en segundo plano {} de Claude Code: se \
             para antes de retomarla",
            link.session_id, job.id
        );
        stop_live_job(&paths, link.config_dir.as_deref(), &job).map_err(|e| {
            std::io::Error::other(format!(
                "su conversación sigue en el trabajo en segundo plano {} de Claude Code, que no \
                 se pudo parar: {e}",
                job.id
            ))
        })
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
}

/// Contesta el menú que Claude tiene en pantalla (sus preguntas, un permiso, el plan…) pulsando
/// las teclas que tocan; ver [`prompt::answer`].
async fn api_answer(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<prompt::Request>,
) -> Response {
    if let Err(e) = req.check_expect() {
        return error(StatusCode::BAD_REQUEST, e);
    }
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let _one = st.turn(&s.id).await;
    let hello = Hello {
        role: Role::Viewer,
        cols: 80,
        rows: 24,
    };
    let Ok(stream) = holder_connect(&st, &s.id, hello).await else {
        return error(StatusCode::CONFLICT, "la sesión no está en marcha");
    };
    let (rd, wr) = crate::ipc::split(stream);
    let mut scr = prompt::Screen::new(rd, wr);
    match prompt::answer(&mut scr, &req).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}

/// El cuerpo de una petición, como JSON: si no lo es, 400 con `{"error"}` (como el resto de
/// errores de la API).
fn json_body(body: &Bytes) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::from_slice(body)
}

fn bad_body(e: &serde_json::Error) -> Response {
    error(
        StatusCode::BAD_REQUEST,
        format!("el cuerpo no es JSON válido: {e}"),
    )
}

/// Una secuencia de teclas en la sesión `id`, en una tarea aparte con el turno de la sesión: si
/// se corta la petición, la secuencia sigue hasta el final (a medias dejaría `/model` en la caja
/// o un menú abierto).
async fn typing<T: Send + 'static>(
    st: &Arc<AppState>,
    id: &str,
    steps: impl FnOnce(
        Arc<AppState>,
        HolderScreen,
    ) -> futures_util::future::BoxFuture<'static, Result<T, String>>
    + Send
    + 'static,
) -> Result<T, Response> {
    let (st, id) = (st.clone(), id.to_owned());
    let task = tokio::spawn(async move {
        let _one = st.turn(&id).await;
        let Some(scr) = session_screen(&st, &id).await else {
            return Err("la sesión no está en marcha".to_owned());
        };
        steps(st.clone(), scr).await
    });
    match task.await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(error(StatusCode::CONFLICT, e)),
        Err(e) => Err(error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

/// Cambia el modo de permisos de Claude (`{"mode": "plan"}`) con shift+tab; ver
/// [`prompt::set_mode`].
async fn api_mode(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(e) => return bad_body(&e),
    };
    let Some(want) = body.get("mode").and_then(serde_json::Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "falta el modo");
    };
    let Some(mode) = prompt::Mode::from_name(want) else {
        return error(
            StatusCode::BAD_REQUEST,
            format!("modo desconocido: «{want}»"),
        );
    };
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let done = typing(&st, &s.id, move |_, mut scr| {
        Box::pin(async move { prompt::set_mode(&mut scr, mode).await })
    })
    .await;
    match done {
        Ok(m) => Json(serde_json::json!({ "ok": true, "mode": m.name() })).into_response(),
        Err(r) => r,
    }
}

/// Cambia el modelo de Claude solo para esta sesión (`{"model": "Opus 5.5"}`) con su menú de
/// `/model`; ver [`prompt::set_model`].
async fn api_model(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(e) => return bad_body(&e),
    };
    let Some(want) = body
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
    else {
        return error(StatusCode::BAD_REQUEST, "falta el modelo");
    };
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if s.provider.is_some() {
        return utebo_model(&st, &s, &want).await;
    }
    let Some(link) = s.claude.clone() else {
        return error(StatusCode::CONFLICT, "en esta sesión no hay ningún Claude");
    };
    let busy = st.views.borrow().sessions.iter().any(|v| {
        v.id == s.id
            && v.claude
                .as_ref()
                .is_some_and(|c| c.status.as_deref() == Some("busy"))
    });
    if busy {
        return error(
            StatusCode::CONFLICT,
            "Claude está trabajando: espera a que termine",
        );
    }
    let sid = s.id.clone();
    // Todo, también apuntar lo que se vio y lo elegido, en la tarea: si se corta la petición,
    // el modelo cambia igual y queda apuntado.
    let done = typing(&st, &s.id, move |st, mut scr| {
        Box::pin(async move {
            // Lo que mide la transcripción ahora: lo que Claude conteste después dirá su modelo.
            let at = {
                let (st, link) = (st.clone(), link.clone());
                tokio::task::spawn_blocking(move || {
                    transcript_of(&st, &link)
                        .and_then(|p| std::fs::metadata(p).ok())
                        .map_or(0, |m| m.len())
                })
                .await
                .unwrap_or(0)
            };
            let mut seen = None;
            let result = prompt::set_model(&mut scr, &want, &mut seen).await;
            if let Some(models) = seen {
                st.remember_models(models);
            }
            let model = result?;
            st.model_chosen.lock().expect("modelo elegido").insert(
                sid,
                ModelChosen {
                    session_id: link.session_id,
                    model: model.clone(),
                    at,
                },
            );
            st.refresh.notify_one();
            Ok(model)
        })
    })
    .await;
    match done {
        Ok(model) => Json(serde_json::json!({ "ok": true, "model": model })).into_response(),
        Err(r) => r,
    }
}

/// Manda ya a Claude lo que tiene en cola (ctrl+x ctrl+s); ver [`prompt::send_queue`].
async fn api_queue_send(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let done = typing(&st, &s.id, move |_, mut scr| {
        Box::pin(async move { prompt::send_queue(&mut scr).await })
    })
    .await;
    match done {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(r) => r,
    }
}

/// Saca de la cola de Claude lo que tiene (↑) y lo borra de su caja, para editarlo en el chat:
/// devuelve el texto, tal como lo apuntó la transcripción. Ver [`prompt::edit_queue`].
async fn api_queue_edit(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some(link) = s.claude.clone() else {
        return error(StatusCode::CONFLICT, "en esta sesión no hay ningún Claude");
    };
    let done = typing(&st, &s.id, move |st, mut scr| {
        Box::pin(async move {
            // La cola de ahora y hasta dónde está leída la transcripción: lo que saque ↑ se
            // apunta después.
            let (path, queued, from) = tokio::task::spawn_blocking(move || {
                let path = transcript_of(&st, &link);
                let (queued, from) = path.as_deref().map(|p| st.queue_of(p)).unwrap_or_default();
                (path, queued, from)
            })
            .await
            .map_err(|e| e.to_string())?;
            let popped = move || {
                path.as_deref()
                    .map(|p| crate::transcript::popped_since(p, from))
                    .unwrap_or_default()
            };
            prompt::edit_queue(&mut scr, &queued, popped).await
        })
    })
    .await;
    match done {
        Ok(text) => Json(serde_json::json!({ "ok": true, "text": text })).into_response(),
        Err(r) => r,
    }
}

/// La pantalla de la sesión, como visor de su guardián (para leerla y teclear); `None` si no
/// está en marcha.
async fn session_screen(st: &AppState, id: &str) -> Option<HolderScreen> {
    if !launch::is_alive(&st.paths, id) {
        return None;
    }
    let hello = Hello {
        role: Role::Viewer,
        cols: 80,
        rows: 24,
    };
    let stream = holder_connect(st, id, hello).await.ok()?;
    let (rd, wr) = crate::ipc::split(stream);
    Some(prompt::Screen::new(rd, wr))
}

/// El usuario ha visto la sesión: deja de estar «sin leer».
async fn api_seen(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let res = st
        .registry
        .lock()
        .await
        .update(&s.id, |x| x.seen = now_ms());
    st.refresh.notify_one();
    match res {
        Ok(_) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => registry_error(e),
    }
}

#[derive(Deserialize)]
struct AlertRequest {
    text: String,
    /// `low`, `normal` (sin ella) o `urgent`: ver [`Urgency::of_json`].
    #[serde(default)]
    urgency: Option<serde_json::Value>,
}

/// La sesión avisa al usuario (la herramienta `alert` del MCP de nido).
async fn api_alert(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<AlertRequest>,
) -> Response {
    let Some(text) = alert_text(&req.text) else {
        return error(StatusCode::BAD_REQUEST, "la alerta no tiene texto");
    };
    let urgency = match Urgency::of_json(req.urgency.as_ref()) {
        Ok(u) => u,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    match st.session_alert(&id, &text, urgency).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => registry_error(e),
    }
}

/// Arrancarla o pararla a mano decide si vuelve a arrancar al reiniciar el equipo o nido: se
/// queda como la dejaste.
pub(crate) async fn remember_running(st: &AppState, id: &str, running: bool) {
    let mut reg = st.registry.lock().await;
    if reg.get(id).is_some_and(|s| s.autostart != running)
        && let Err(e) = reg.update(id, |s| s.autostart = running)
    {
        eprintln!("nido: no se pudo guardar el autoarranque de {id}: {e}");
    }
}

/// Lo que pasó al lanzar el guardián de una sesión (`launch_and_wait`).
pub(crate) enum Launch {
    /// Arrancó.
    Ready,
    /// Sigue sin estar lista tras `ALIVE_WAIT` (`alive`: su socket ya contesta). Se sigue mirando
    /// en segundo plano (`watch_slow_launch`).
    Slow { alive: bool },
    /// Se murió al arrancar, y por qué: «la sesión no arrancó: …».
    Died(String),
    /// Se murió, pero hay otro guardián atendiendo la sesión (la lanzó otro a la vez): ya estaba
    /// en marcha.
    Running,
}

/// Lo más que se sigue mirando, en segundo plano, un arranque que tarda (`watch_slow_launch`).
const SLOW_LAUNCH_WAIT: Duration = Duration::from_secs(60);
/// Desde que se lanza, lo que se espera antes de dar por muerto un guardián que no dejó nota ni
/// está (ni socket ni proceso): hasta quedarse el socket no apunta su pid, y lanzarlo puede tardar.
const SILENT_DEATH_GRACE: Duration = Duration::from_secs(10);

/// Lanza el guardián de la sesión y espera a que la arranque. Si se muere antes, se sabe por qué
/// (su nota de salida): sin esto, una sesión que no arranca se quedaba parada sin decir nada.
/// `Err`: no se pudo ni lanzar. Quien llama tiene el candado de arrancarla (`launch_lock`)
/// hasta haber apuntado el autoarranque.
async fn launch_and_wait(st: &AppState, id: &str) -> std::io::Result<Launch> {
    let err = |e: std::io::Error| std::io::Error::other(format!("no se pudo arrancar: {e}"));
    let token = launch::new_launch_token().map_err(err)?;
    launch::clear_launch_marks(&st.paths, id);
    st.launch_tokens
        .lock()
        .expect("arranques")
        .insert(id.to_owned(), token.clone());
    let started = tokio::time::Instant::now();
    launch::start(&st.paths, st.launcher, id, Some(&token)).map_err(err)?;
    let until = started + ALIVE_WAIT;
    loop {
        match launch::launched(&st.paths, id, &token) {
            launch::Launched::Ready => return Ok(Launch::Ready),
            // El nuestro perdió con otro guardián que sí la atiende («ya hay un guardián en …»).
            launch::Launched::Died(_) if launch::is_alive(&st.paths, id) => {
                return Ok(Launch::Running);
            }
            launch::Launched::Died(why) => {
                return Ok(Launch::Died(format!("la sesión no arrancó: {why}")));
            }
            launch::Launched::Pending if tokio::time::Instant::now() >= until => {
                let alive = launch::is_alive(&st.paths, id);
                // Con el socket, quien llama apunta el autoarranque; sin él, no (aún).
                watch_slow_launch(st, id, token, started, alive);
                return Ok(Launch::Slow { alive });
            }
            launch::Launched::Pending => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// Cómo va el guardián lanzado en `started` con la contraseña `token`: lo que diga
/// `launch::launched` y, pasado `SILENT_DEATH_GRACE`, muerto si ya no está ni su socket ni su
/// proceso aunque no dejara nota (lo mató el sistema, p. ej. por memoria).
fn launch_fate(
    st: &AppState,
    id: &str,
    token: &str,
    started: tokio::time::Instant,
) -> launch::Launched {
    match launch::launched(&st.paths, id, token) {
        launch::Launched::Pending
            if started.elapsed() >= SILENT_DEATH_GRACE
                && !launch::is_alive(&st.paths, id)
                && !launch::holder_running(&st.paths, id) =>
        {
            launch::Launched::Died("el guardián terminó sin decir por qué".to_owned())
        }
        fate => fate,
    }
}

/// Un arranque que no estaba listo a tiempo (`Launch::Slow`; p. ej. leyendo un historial grande)
/// se sigue mirando un rato. Si al final el guardián se muere sin arrancarla, que no vuelva a
/// intentarlo sola con el equipo, y que se vea. Si arranca y quien la lanzó no apuntó el
/// autoarranque (`autostart_set`: contestó que no llegó a arrancar), se apunta entonces.
fn watch_slow_launch(
    st: &AppState,
    id: &str,
    token: String,
    started: tokio::time::Instant,
    autostart_set: bool,
) {
    let Some(st) = st.this.upgrade() else {
        return;
    };
    let id = id.to_owned();
    tokio::spawn(async move {
        // Que siga siendo el último arranque de la sesión (no se borró ni se volvió a arrancar).
        let current = || st.launch_tokens.lock().expect("arranques").get(&id) == Some(&token);
        while started.elapsed() < SLOW_LAUNCH_WAIT && current() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if launch_fate(&st, &id, &token, started) == launch::Launched::Pending {
                continue;
            }
            // Con el candado: quien la lanzó ya apuntó el autoarranque, y lo que haya pasado
            // mientras (pararla, borrarla, otro arranque) ya pasó: se vuelve a mirar.
            let _one = st.launch_lock(&id).await;
            if !current() {
                return;
            }
            let alive = launch::is_alive(&st.paths, &id);
            match launch_fate(&st, &id, &token, started) {
                launch::Launched::Ready if alive && !autostart_set => {
                    remember_running(&st, &id, true).await;
                    st.refresh.notify_one();
                }
                launch::Launched::Died(why) if !alive => {
                    eprintln!("nido: {id}: la sesión no arrancó: {why}");
                    remember_running(&st, &id, false).await;
                    st.refresh.notify_one();
                }
                _ => {}
            }
            return;
        }
    });
}

/// Arranca la sesión si no está viva (retoma su conversación) y espera a que la arranque su
/// guardián (como mucho `ALIVE_WAIT`). `Ok(true)`: en marcha, o al menos su guardián contesta;
/// `Ok(false)`: no llegó a arrancar en ese tiempo (y el autoarranque queda como estaba).
pub(crate) async fn start_session(st: &AppState, id: &str) -> std::io::Result<bool> {
    let _one = st.launch_lock(id).await;
    // Ya con el candado: si otro la estaba borrando, ya no está; si la estaba arrancando, ya está
    // viva.
    if st.registry.lock().await.get(id).is_none() {
        return Err(std::io::Error::other(format!("no hay ninguna sesión {id}")));
    }
    if !launch::is_alive(&st.paths, id) {
        stop_running_job(st, id).await?;
        let hold = st.launching(id);
        // Si no se pudo ni lanzar, la retención se tira (y el autoarranque queda como estaba).
        match launch_and_wait(st, id).await? {
            Launch::Ready | Launch::Slow { alive: true } => st.launched(id, hold),
            Launch::Slow { alive: false } => {
                // Puede que aún arranque: lo suyo, como si sí.
                st.launched(id, hold);
                return Ok(false);
            }
            // La lanzó otro: suyo es lo de su arranque (la retención se tira), y el autoarranque
            // lo apuntó quien la arrancó.
            Launch::Running => return Ok(true),
            Launch::Died(why) => {
                // No arrancó: que no lo intente otra vez sola al arrancar el equipo.
                remember_running(st, id, false).await;
                st.refresh.notify_one();
                return Err(std::io::Error::other(why));
            }
        }
    }
    remember_running(st, id, true).await;
    st.refresh.notify_one();
    Ok(true)
}

async fn api_start(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    // Una de utebo/ia sin clave en este equipo no arrancaría (lo diría su guardián): ya.
    if s.provider.is_some() {
        if !st.utebo.has_key() {
            return error(StatusCode::CONFLICT, crate::utebo::MISSING_KEY);
        }
        wait_utebo_mcp(&st).await;
    }
    match start_session(&st, &s.id).await {
        Ok(true) => Json(serde_json::json!({ "ok": true })).into_response(),
        Ok(false) => error(StatusCode::GATEWAY_TIMEOUT, "la sesión no llegó a arrancar"),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Para la sesión y apunta que se queda parada (no vuelve a arrancar con el equipo).
/// Con los avisos de `stop_and_wait`.
pub async fn stop_session(st: &AppState, id: &str) -> Vec<String> {
    // Después de un arranque en marcha, no a la vez: si no, el arranque la daría por arrancada.
    let _one = st.launch_lock(id).await;
    // Un arranque lento que se vigila (`watch_slow_launch`) ya no es el último: que no vuelva a
    // apuntar el autoarranque si acaba arrancando.
    st.launch_tokens.lock().expect("arranques").remove(id);
    let warnings = stop_and_wait(st, id).await;
    remember_running(st, id, false).await;
    st.refresh.notify_one();
    warnings
}

async fn api_stop(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let warnings = stop_session(&st, &s.id).await;
    Json(warned(serde_json::json!({ "ok": true }), &warnings)).into_response()
}

/// Al reiniciar, el guardián de antes no se fue.
const HOLDER_STILL_RUNNING: &str = "no se pudo parar: su guardián sigue en marcha";

async fn api_restart(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match restart_session(&st, &s.id).await {
        Ok(warnings) => Json(warned(serde_json::json!({ "ok": true }), &warnings)).into_response(),
        Err((code, msg)) => error(code, msg),
    }
}

/// Para la sesión y la vuelve a arrancar (Claude retoma su conversación): los avisos de
/// `stop_and_wait`, o el error. Si su guardián no se fue, sigue en marcha la de antes
/// (`HOLDER_STILL_RUNNING`).
pub(crate) async fn restart_session(
    st: &AppState,
    id: &str,
) -> Result<Vec<String>, (StatusCode, String)> {
    restart_with(st, id, None).await
}

/// `restart_session` y, con `privileged`, la marca de privilegiada: se escribe con la de antes ya
/// parada (antes, la que sigue en marcha la tendría sin su modo). Si era ponerla y no llega a
/// arrancar con ella, se quita; quitarla se queda hecho.
async fn restart_with(
    st: &AppState,
    id: &str,
    privileged: Option<bool>,
) -> Result<Vec<String>, (StatusCode, String)> {
    let fail = |code: StatusCode, msg: &str| Err((code, msg.to_owned()));
    // Un arranque a la vez (y antes que el de parar, que coge `stop_and_wait`).
    let _one = st.launch_lock(id).await;
    // Ya con el candado: si otro la estaba borrando, ya no está.
    let Some(was) = st.registry.lock().await.get(id).map(|s| s.privileged) else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("no hay ninguna sesión {id:?}"),
        ));
    };
    // Antes de pararla, que el registro tenga la conversación actual para retomarla.
    st.scan().await;
    // Retenida ya antes de pararla: el `nido mcp` de antes aún recoge.
    let hold = st.launching(id);
    let warnings = stop_and_wait(st, id).await;
    // Su guardián no se fue (pasado `HOLDER_STOP_WAIT`): sigue en marcha, y lanzar otro solo
    // acabaría en «ya hay un guardián». Que se diga, y que su bandeja siga como estaba.
    if launch::is_alive(&st.paths, id) {
        st.inbox.not_stopped(id);
        return fail(StatusCode::INTERNAL_SERVER_ERROR, HOLDER_STILL_RUNNING);
    }
    if let Err(e) = stop_running_job(st, id).await {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    let set_mark = |on: bool| async move {
        let r = st.registry.lock().await.update(id, |x| x.privileged = on);
        st.refresh.notify_one();
        r
    };
    if let Some(on) = privileged
        && let Err(e) = set_mark(on).await
    {
        remember_running(st, id, false).await;
        return Err((
            registry_status(&e),
            format!("{e} (la sesión se ha quedado parada)"),
        ));
    }
    // No arrancó con la marca nueva: si era ponerla, como estaba (parada, sin ella). Quitarla se
    // queda hecho aunque no arranque: es el lado seguro.
    let undo = || async {
        if privileged == Some(true)
            && !was
            && let Err(e) = set_mark(was).await
        {
            eprintln!("nido: no se pudo devolver la marca de privilegiada de {id}: {e}");
        }
    };
    let res = match launch_and_wait(st, id).await {
        Ok(res) => res,
        Err(e) => {
            undo().await;
            return fail(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    match res {
        Launch::Ready | Launch::Slow { alive: true } => st.launched(id, hold),
        Launch::Slow { alive: false } => {
            st.launched(id, hold);
            // Puede acabar arrancando, ya con el modo nuevo: la marca se queda, y se dice.
            return fail(
                StatusCode::GATEWAY_TIMEOUT,
                if privileged.is_some() {
                    "la sesión no llegó a arrancar (la marca ya está cambiada: arrancará con ella)"
                } else {
                    "la sesión no llegó a arrancar"
                },
            );
        }
        // Con el candado cogido, otro guardián solo puede ser el de antes, que no se fue: no se
        // reinició.
        Launch::Running => {
            undo().await;
            st.inbox.not_stopped(id);
            return fail(StatusCode::INTERNAL_SERVER_ERROR, HOLDER_STILL_RUNNING);
        }
        Launch::Died(why) => {
            undo().await;
            remember_running(st, id, false).await;
            st.refresh.notify_one();
            return fail(StatusCode::INTERNAL_SERVER_ERROR, &why);
        }
    }
    remember_running(st, id, true).await;
    st.refresh.notify_one();
    Ok(warnings)
}

/// El 409 de `api_privilege` (con `working: true`): la web y la app preguntan y repiten con
/// `force`; la consola, con `--force`.
pub const PRIVILEGE_WORKING: &str = "está trabajando: reiniciarla cortaría su turno";

/// Lo que dice `api_privilege` si la sesión, parada al pedirlo, arrancó antes de poder cambiar la
/// marca.
pub const PRIVILEGE_STARTED: &str = "la sesión acaba de arrancar: vuelve a intentarlo";

/// Lo que dice `api_privilege` al marcar una sesión de utebo/ia: otro modelo no maneja las demás
/// sesiones (ver `Paths::privileged`).
pub const UTEBO_NOT_PRIVILEGED: &str = "una sesión de utebo/ia no puede ser privilegiada";

/// Lo que dice `api_privilege` a una petición que viene de una sesión (y `nido privilege` desde
/// dentro de una).
pub const PRIVILEGE_ONLY_USER: &str = "la marca de privilegiada solo la cambia el usuario, desde \
    fuera de una sesión de nido: la web, la app o una terminal que no sea de nido";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivilegeRequest {
    on: bool,
    /// Aunque esté trabajando (se corta su turno).
    #[serde(default)]
    force: bool,
}

/// Qué hacer al cambiar la marca de privilegiada de una sesión (ver `api_privilege`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeStep {
    /// Ya está así: nada.
    Nothing,
    /// Parada: solo la marca (arrancará con el modo nuevo).
    Mark,
    /// En marcha: la marca y reiniciarla, retomando su conversación.
    Restart,
    /// Trabajando y sin `force`: se pregunta antes (409 con `working: true`).
    Working,
}

pub fn privilege_step(
    was: bool,
    on: bool,
    alive: bool,
    working: bool,
    force: bool,
) -> PrivilegeStep {
    match () {
        _ if was == on => PrivilegeStep::Nothing,
        _ if !alive => PrivilegeStep::Mark,
        _ if working && !force => PrivilegeStep::Working,
        _ => PrivilegeStep::Restart,
    }
}

/// `POST /api/v1/sessions/{id}/privilege` `{on, force?}`: la hace privilegiada (sin permisos, y
/// puede actuar sobre las demás: ver `mcp_api::may_act`) o se lo quita. Si está en marcha, se
/// reinicia con el modo nuevo retomando su conversación; si trabaja, solo con `force` (si no,
/// 409 con `working: true`). Solo para el usuario (la consola, la web y la app): ninguna
/// herramienta del MCP la cambia, y una petición que dice venir de una sesión
/// (`X-Nido-Session`) no vale.
async fn api_privilege(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<PrivilegeRequest>,
) -> Response {
    if headers.contains_key("x-nido-session") {
        return error(StatusCode::FORBIDDEN, PRIVILEGE_ONLY_USER);
    }
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    // Quitarla vale siempre.
    if req.on && s.claude.is_none() {
        return error(
            StatusCode::BAD_REQUEST,
            "solo una sesión de Claude puede ser privilegiada",
        );
    }
    if req.on && st.paths.is_consultas(&s.cwd) {
        return error(
            StatusCode::BAD_REQUEST,
            "la sesión de consultas de la voz no puede ser privilegiada",
        );
    }
    if req.on && s.provider.is_some() {
        return error(StatusCode::BAD_REQUEST, UTEBO_NOT_PRIVILEGED);
    }
    let alive = launch::is_alive(&st.paths, &s.id);
    let working = alive && crate::mcp_api::working(&st, &s.id).await;
    let ok = |warnings: &[String]| {
        Json(warned(
            serde_json::json!({ "ok": true, "privileged": req.on }),
            warnings,
        ))
        .into_response()
    };
    match privilege_step(s.privileged, req.on, alive, working, req.force) {
        PrivilegeStep::Nothing => ok(&[]),
        PrivilegeStep::Working => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": i18n::tr(PRIVILEGE_WORKING),
                "working": true,
            })),
        )
            .into_response(),
        PrivilegeStep::Mark => {
            // Con el candado de arrancar, y mirando otra vez que siga parada: si arrancó entre
            // medias, iría sin el modo de su marca.
            let _one = st.launch_lock(&s.id).await;
            if launch::is_alive(&st.paths, &s.id) {
                return error(StatusCode::CONFLICT, PRIVILEGE_STARTED);
            }
            let r = st
                .registry
                .lock()
                .await
                .update(&s.id, |x| x.privileged = req.on);
            st.refresh.notify_one();
            match r {
                Ok(_) => ok(&[]),
                Err(e) => registry_error(e),
            }
        }
        PrivilegeStep::Restart => {
            eprintln!(
                "nido: «{}» ({}) {}: se reinicia",
                s.name,
                s.id,
                if req.on {
                    "pasa a ser privilegiada"
                } else {
                    "deja de ser privilegiada"
                }
            );
            match restart_with(&st, &s.id, Some(req.on)).await {
                Ok(warnings) => ok(&warnings),
                Err((code, msg)) => error(code, msg),
            }
        }
    }
}

async fn api_delete(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match delete_session(&st, &s.id).await {
        Ok(warnings) => Json(warned(serde_json::json!({ "ok": true }), &warnings)).into_response(),
        Err(e) => registry_error(e),
    }
}

/// La para, la quita del registro y borra su estado (historial, registro del guardián).
/// Con los avisos de `stop_and_wait`.
pub(crate) async fn delete_session(st: &AppState, id: &str) -> Result<Vec<String>, RegistryError> {
    // Como al pararla: no a la vez que un arranque (que la volvería a lanzar ya borrada).
    let _one = st.launch_lock(id).await;
    let warnings = stop_and_wait(st, id).await;
    // El último resumen de su plan, para sus enlaces del tablero, que se cierran (parada, ya no
    // cambia). Puede leer del disco: fuera del hilo.
    let last = {
        let (plans, id) = (st.plans.clone(), id.to_owned());
        tokio::task::spawn_blocking(move || plans.try_summary(&id))
            .await
            .ok()
            .and_then(Result::ok)
    };
    let res = st.registry.lock().await.remove(id);
    if res.is_ok() {
        use crate::board_progress::{LastPlan, link_plan};
        let last = match last {
            None => LastPlan::Unknown,
            Some(None) => LastPlan::NoPlan,
            Some(Some(s)) => LastPlan::Summary(link_plan(&s)),
        };
        st.progress.session_deleted(id, now_ms(), last);
    }
    st.mcp_cursors.forget(id);
    st.inbox.forget(id);
    st.launch_tokens.lock().expect("arranques").remove(id);
    st.asks.cancel_session(id);
    st.browser_asks.cancel_session(id);
    // Los navegadores que usó pueden cerrar su grupo de pestañas.
    if res.is_ok() {
        crate::browser::session_gone(st, id);
    }
    // Sus ficheros, sus secretos y sus envíos: se cerró. Borrar puede tardar: fuera del hilo.
    let (dir, secrets, outbox, plans) = (
        st.paths.session_state(id),
        st.secrets.clone(),
        st.outbox.clone(),
        st.plans.clone(),
    );
    let id_ = id.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        // Antes de borrar la carpeta: espera al plan que se esté guardando, y los cambios que
        // lleguen después fallan en vez de volver a crearla.
        plans.forget(&id_);
        let _ = std::fs::remove_dir_all(dir);
        secrets.forget_session(&id_);
        outbox.forget(&id_);
    })
    .await;
    st.refresh.notify_one();
    res.map(|_| warnings)
}

/// `GET /api/v1/sessions/{id}/plan`: el plan de la sesión, con sus horas (ms desde 1970); 404 si
/// no tiene.
async fn api_plan(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    // La primera vez se lee del disco: fuera del hilo de tokio.
    let plan = tokio::task::spawn_blocking(move || st.plans.get(&s.id)).await;
    match plan {
        Ok(Some(plan)) => Json(plan).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "esta sesión no tiene plan"),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Ha cambiado el plan de la sesión `id`: la lista, otra vez (con el `rev` nuevo de su
/// resumen), y su resumen a sus enlaces del tablero (`board_progress`, a su ritmo).
pub fn plan_changed(st: &AppState, id: &str) {
    st.refresh.notify_one();
    st.progress.plan_changed(id);
}

#[derive(Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    all: bool,
    /// Solo la pantalla actual (la franja en vivo de la vista chat).
    #[serde(default)]
    screen: bool,
}

pub(crate) async fn holder_connect(
    st: &AppState,
    id: &str,
    hello: Hello,
) -> std::io::Result<crate::ipc::Stream> {
    let mut stream = crate::ipc::connect(&st.paths.socket(id)).await?;
    proto::write_frame(&mut stream, &Frame::Hello(hello)).await?;
    Ok(stream)
}

/// Como visor (80×24), al guardián que atiende en `socket`.
async fn viewer_at(socket: &std::path::Path) -> std::io::Result<HolderScreen> {
    let mut stream = crate::ipc::connect(socket).await?;
    let hello = Hello {
        role: Role::Viewer,
        cols: 80,
        rows: 24,
    };
    proto::write_frame(&mut stream, &Frame::Hello(hello)).await?;
    let (rd, wr) = crate::ipc::split(stream);
    Ok(prompt::Screen::new(rd, wr))
}

async fn api_history(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<HistoryQuery>,
    headers: axum::http::HeaderMap,
) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let text = if launch::is_alive(&st.paths, &s.id) {
        let hello = Hello {
            role: Role::Viewer,
            cols: 80,
            rows: 24,
        };
        let fetch = async {
            let mut stream = holder_connect(&st, &s.id, hello).await?;
            proto::write_frame(
                &mut stream,
                &Frame::HistoryRequest(HistoryRequest {
                    all: q.all,
                    screen: q.screen,
                    launch: None,
                    cursor: false,
                }),
            )
            .await?;
            loop {
                match proto::read_frame(&mut stream).await? {
                    Some(Frame::History(b)) => return Ok(String::from_utf8_lossy(&b).into_owned()),
                    Some(_) => continue,
                    None => return Err(std::io::Error::other("el guardián cerró")),
                }
            }
        };
        match tokio::time::timeout(Duration::from_secs(5), fetch).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => return error(StatusCode::BAD_GATEWAY, e.to_string()),
            Err(_) => return error(StatusCode::GATEWAY_TIMEOUT, "el guardián no respondió"),
        }
    } else {
        // Parada: lo que quedó en disco (y pantalla, ninguna).
        match crate::history::History::open_read_only(&st.paths.history(&s.id))
            .ok()
            .filter(|_| !q.screen)
        {
            Some(h) => h.text(q.all),
            None => String::new(),
        }
    };
    let mut hasher = std::hash::DefaultHasher::new();
    std::hash::Hash::hash(&text, &mut hasher);
    let etag = format!("\"{:016x}\"", std::hash::Hasher::finish(&hasher));
    // Se pide cada segundo y medio y casi siempre es igual: un 304 no lleva cuerpo.
    let cache = [
        (header::CACHE_CONTROL, "no-cache".to_owned()),
        (header::ETAG, etag.clone()),
    ];
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == etag);
    if unchanged {
        return (StatusCode::NOT_MODIFIED, cache).into_response();
    }
    (
        cache,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text,
    )
        .into_response()
}

#[derive(Deserialize)]
struct ChatQuery {
    /// Dónde se quedó la consulta anterior (0: desde el principio).
    #[serde(default)]
    offset: u64,
    /// Al empezar, solo los últimos N mensajes.
    limit: Option<usize>,
    /// En vez de lo anterior, los mensajes alrededor de este punto (el `at` de un mensaje).
    around: Option<u64>,
    /// Con `around`: cuántos mensajes antes y desde ese punto.
    before: Option<usize>,
    after: Option<usize>,
    /// Con `around`: la conversación de ese `at`; si ya no es la actual, 409.
    sid: Option<String>,
}

/// Con `around`, cuántos mensajes a cada lado si no se dice, y como mucho.
const AROUND_DEFAULT: usize = 30;
const AROUND_MAX: usize = 1000;

/// La transcripción de la conversación de Claude, si ya la ha empezado a escribir.
pub(crate) fn transcript_of(st: &AppState, link: &ClaudeLink) -> Option<PathBuf> {
    let config = link
        .config_dir
        .clone()
        .unwrap_or_else(|| claude::default_config_dir(&st.paths.home));
    crate::transcript::find(&config, &link.session_id)
}

/// La conversación de Claude de la sesión, leída de su transcripción, por trozos; o, con
/// `around`, la parte alrededor de un mensaje.
async fn api_chat(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<ChatQuery>,
) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some(link) = s.claude else {
        return error(StatusCode::NOT_FOUND, "en esta sesión no hay ningún Claude");
    };
    if let Some(around) = q.around {
        if q.sid.as_ref().is_some_and(|sid| *sid != link.session_id) {
            return error(
                StatusCode::CONFLICT,
                "esa conversación ya no es la actual de la sesión",
            );
        }
        let before = q.before.unwrap_or(AROUND_DEFAULT).min(AROUND_MAX);
        let after = q.after.unwrap_or(AROUND_DEFAULT).min(AROUND_MAX);
        let st2 = st.clone();
        let read = tokio::task::spawn_blocking(move || match transcript_of(&st2, &link) {
            Some(path) => crate::transcript::read_around(&path, around, before, after)
                .map(|w| (link.session_id, w)),
            None => Ok((link.session_id, crate::transcript::Window::default())),
        })
        .await;
        return match read {
            Ok(Ok((sid, w))) => {
                let more_before = w.more_before;
                let mut v = serde_json::to_value(&w).unwrap_or_default();
                localize_chunk(&mut v);
                v["session_id"] = sid.into();
                v["truncated"] = more_before.into();
                v["reset"] = false.into();
                Json(v).into_response()
            }
            Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    }
    let Some(path) = transcript_of(&st, &link) else {
        // Un Claude recién creado aún no ha escrito nada.
        let empty = serde_json::json!({ "session_id": link.session_id, "offset": 0, "items": [], "results": [], "truncated": false });
        return Json(empty).into_response();
    };
    let limit = Some(q.limit.unwrap_or(300));
    match tokio::task::spawn_blocking(move || crate::transcript::read_chunk(&path, q.offset, limit))
        .await
    {
        Ok(Ok(chunk)) => {
            let mut v = serde_json::to_value(&chunk).unwrap_or_default();
            localize_chunk(&mut v);
            v["session_id"] = serde_json::Value::String(link.session_id);
            Json(v).into_response()
        }
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    limit: Option<usize>,
}

/// Busca en las conversaciones de las sesiones de este equipo: las sesiones cuyo nombre,
/// carpeta o directorio casan, y los mensajes (tuyos y de Claude) que tienen todas las
/// palabras, lo más reciente primero.
async fn api_search(State(st): State<Arc<AppState>>, Query(q): Query<SearchQuery>) -> Response {
    let Some(terms) = crate::search::terms(&q.q) else {
        return error(
            StatusCode::BAD_REQUEST,
            "hay que buscar al menos 2 caracteres",
        );
    };
    let limit = q
        .limit
        .unwrap_or(crate::search::DEFAULT_LIMIT)
        .clamp(1, crate::search::MAX_LIMIT);
    let sessions: Vec<String> = st
        .views
        .borrow()
        .sessions
        .iter()
        .filter(|s| {
            let cwd = s.cwd.to_string_lossy();
            let fields = [s.name.as_str(), s.folder.as_deref().unwrap_or(""), &cwd];
            crate::search::matches_any(&fields, &terms)
        })
        .map(|s| s.id.clone())
        .collect();
    let targets: Vec<crate::search::Target> = st
        .registry
        .lock()
        .await
        .sessions()
        .iter()
        .filter_map(|s| {
            let link = s.claude.as_ref()?;
            Some(crate::search::Target {
                id: s.id.clone(),
                session_id: link.session_id.clone(),
                config_dir: link
                    .config_dir
                    .clone()
                    .unwrap_or_else(|| claude::default_config_dir(&st.paths.home)),
            })
        })
        .collect();
    let one = st.searching.clone().lock_owned().await;
    let index = st.search.clone();
    let search = move || {
        let found = index.search(targets, &terms, limit);
        drop(one);
        found
    };
    match tokio::task::spawn_blocking(search).await {
        Ok((messages, truncated)) => Json(serde_json::json!({
            "sessions": sessions,
            "messages": messages,
            "truncated": truncated,
        }))
        .into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// El canal cifrado con un teléfono por la LAN o la VPN (sin hub). No pide token: la
/// identificación es la de Noise (ver `auth::guard`).
async fn ws_e2e(ws: WebSocketUpgrade, State(st): State<Arc<AppState>>) -> Response {
    ws.max_message_size(e2e::MAX_MSG + 1)
        .on_upgrade(move |socket| e2e_socket(socket, st))
}

async fn e2e_socket(socket: WebSocket, st: Arc<AppState>) {
    use futures_util::{SinkExt, StreamExt};
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (in_tx, in_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    let reader = tokio::spawn(async move {
        while let Some(Ok(m)) = ws_rx.next().await {
            match m {
                Message::Binary(b) => {
                    if in_tx.send(b.to_vec()).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if ws_tx.send(Message::Binary(m.into())).await.is_err() {
                break;
            }
        }
        let _ = ws_tx.close().await;
    });
    e2e::serve(st, in_rx, out_tx).await;
    reader.abort();
    let _ = writer.await;
}

/// Un QR nuevo para emparejar un teléfono (el anterior deja de valer).
#[derive(Deserialize, Default)]
struct PairReq {
    /// Un código reutilizable que vale estos días (para demos), en vez del QR de una vez.
    #[serde(default)]
    days: Option<u64>,
}

async fn api_pair(State(st): State<Arc<AppState>>, body: Option<Json<PairReq>>) -> Response {
    let direct = st.direct.get().cloned().unwrap_or_default();
    let hub = st.hub.pair_info();
    let hub_ref = hub.as_ref().map(|(u, id)| (u.as_str(), id.as_str()));
    let days = body.and_then(|Json(b)| b.days);
    let offer = match days {
        Some(d) => match st.pairing.offer_standing(&st.identity, &direct, hub_ref, d) {
            Ok(o) => o,
            Err(e) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("no se pudo guardar el código: {e}"),
                );
            }
        },
        None => st.pairing.offer(&st.identity, &direct, hub_ref),
    };
    let link = hub.as_ref().map(|(u, _)| pair_link(u, &offer.uri));
    let mut r = serde_json::json!({
        "uri": offer.uri,
        "expires": offer.expires,
        "reusable": days.is_some(),
        "direct": direct,
        "hub": hub.map(|(u, _)| u),
    });
    // Solo con hub: sin él no hay web que abra el enlace.
    if let Some(link) = link {
        r["link"] = link.into();
    }
    Json(r).into_response()
}

/// El enlace del QR de `nido pair` con hub: la web del hub con el código en el `#` (que el
/// navegador no manda al servidor). Lo abre la cámara del móvil y lo leen la web y la app.
fn pair_link(hub: &str, uri: &str) -> String {
    format!(
        "{}/app#nido={}",
        hub.trim_end_matches('/'),
        encode_uri_component(uri)
    )
}

/// Como `encodeURIComponent` de JS: todo menos `A-Za-z0-9-_.!~*'()` va como `%XX` (en UTF-8).
fn encode_uri_component(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Retira el código reutilizable.
async fn api_pair_stop(State(st): State<Arc<AppState>>) -> Response {
    match st.pairing.stop_standing() {
        Ok(had) => Json(serde_json::json!({ "stopped": had })).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn api_phones(State(st): State<Arc<AppState>>) -> Response {
    Json(st.phones.lock().expect("teléfonos").views()).into_response()
}

/// Los equipos del grupo (este incluido).
async fn api_group(State(st): State<Arc<AppState>>) -> Response {
    Json(serde_json::json!({ "members": st.group.members(), "connected": st.hub.status.borrow().connected }))
        .into_response()
}

async fn api_group_invite(State(st): State<Arc<AppState>>) -> Response {
    let (Some(hub), Some(id)) = (st.hub.url(), st.group.self_id()) else {
        return error(
            StatusCode::CONFLICT,
            "para formar un grupo, este equipo tiene que estar conectado al hub (nido hub set …)",
        );
    };
    let (uri, expires) = st.group.invite(&hub, &id);
    Json(serde_json::json!({ "uri": uri, "expires": expires })).into_response()
}

#[derive(Deserialize)]
struct JoinReq {
    code: String,
}

async fn api_group_join(State(st): State<Arc<AppState>>, Json(req): Json<JoinReq>) -> Response {
    match st.join_group(&req.code).await {
        Ok(members) => Json(serde_json::json!({ "members": members })).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

async fn api_group_remove(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if st.group.self_id().as_deref() == Some(id.as_str()) {
        return error(
            StatusCode::BAD_REQUEST,
            "para sacar este equipo, hazlo desde otro del grupo",
        );
    }
    let (found, rotated) = st.group.remove_member_rotating(&id);
    if found {
        said_rotated(rotated);
        st.group_dirty.notify_one();
        StatusCode::NO_CONTENT.into_response()
    } else {
        error(StatusCode::NOT_FOUND, "ese equipo no está en el grupo")
    }
}

/// Tras quitar un equipo o un dispositivo del grupo, la clave del tablero cambia, en el mismo
/// cambio que la baja (`Group::remove_member_rotating`, `remove_device_rotating`): lo que se
/// cifre desde ahora no lo lee quien se fue, y la tarea del llavero (`board::spawn_upkeep`)
/// recifra lo de antes. Solo donde se quita: al enterarse de que lo quitó otro equipo
/// (`apply_group`) no, que ese ya rotó. Con el llavero vacío no hay nada que cambiar: quien se
/// fue no tenía ninguna clave. Si no se puede guardar, la baja queda en el estado y la tarea del
/// llavero (aquí o en otro equipo) rota en cuanto pueda (`Group::rotate_if_due`).
fn said_rotated(rotated: Option<crate::group::BoardKey>) {
    if let Some(k) = rotated {
        eprintln!("nido: la clave del tablero ha cambiado ({})", k.kid);
    }
}

/// Quita un dispositivo de este equipo y de todo el grupo (por su clave). Si estaba en el grupo,
/// cambia la clave del tablero (`said_rotated`); por aquí pasa también el que se sale solo
/// (`api_remove_me`).
fn remove_phone(st: &AppState, id: &str) -> Response {
    // Un navegador no está en los dispositivos del grupo: se quita como navegador.
    let browser = st
        .phones
        .lock()
        .expect("teléfonos")
        .list()
        .iter()
        .any(|p| p.id == id && p.scope == e2e::Scope::Browser);
    if browser {
        return match crate::browser::remove(st, id) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(f) => f.into_response(),
        };
    }
    // Fuera de aquí antes de rotar: que no pueda pedir la clave nueva entre medias.
    let (key, given, removed) = {
        let mut phones = st.phones.lock().expect("teléfonos");
        let (key, given) = phones
            .list()
            .iter()
            .find(|p| p.id == id)
            .map(|p| (Some(p.key.clone()), p.board_kids.clone()))
            .unwrap_or_default();
        (key, given, phones.remove(id))
    };
    if let Some(k) = &key {
        let (_, rotated) = st.group.remove_device_rotating(k);
        said_rotated(rotated);
        // Si el grupo ya traía su baja (de otro equipo, sin aplicar aún), no ha rotado: rota si
        // se llevó la actual.
        st.rotate_if_given(&given);
        st.group_dirty.notify_one();
    }
    // Sus sesiones del hub, fuera también; aunque no se haya podido guardar la baja, de la
    // memoria ya ha salido.
    if key.is_some() {
        st.hub.unsession(id);
    }
    match removed {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "ese teléfono no está emparejado"),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn api_remove_phone(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    // Quitarlo aquí es quitarlo en todo el grupo.
    remove_phone(&st, &id)
}

/// `DELETE /api/v1/phones/me`: el dispositivo que llama (por su token) se da de baja: «Cerrar
/// sesión» en la web. Con el token principal no hay dispositivo que quitar.
async fn api_remove_me(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let id = crate::auth::bearer(&headers)
        .and_then(|t| st.phones.lock().expect("teléfonos").id_by_token(t));
    match id {
        Some(id) => remove_phone(&st, &id),
        None => error(
            StatusCode::BAD_REQUEST,
            "solo un teléfono o una web emparejados pueden cerrar su sesión",
        ),
    }
}

async fn ws_events(ws: WebSocketUpgrade, State(st): State<Arc<AppState>>) -> Response {
    ws.on_upgrade(move |socket| events(socket, st))
}

/// Lo que va por `/api/v1/events`: la lista y la cuenta de este nido en el hub
/// (`{"name","lang"}`, o `null`). La cuenta va dentro de la lista y no en un mensaje aparte: la
/// app y la web anteriores leerían cualquier otro mensaje como una lista vacía (y dejarían el
/// equipo sin sesiones); un campo de más lo ignoran.
#[derive(Serialize)]
struct Event<'a> {
    #[serde(flatten)]
    listing: &'a Listing,
    account: Option<&'a serde_json::Value>,
}

async fn events(mut socket: WebSocket, st: Arc<AppState>) {
    let mut rx = st.views.subscribe();
    let mut hub = st.hub.status.subscribe();
    st.scan().await;
    // La cuenta que lleva la última lista mandada: el estado del hub avisa también de otras
    // cosas (conectado o no, el error), y por eso no se manda otra lista.
    let mut account;
    loop {
        // La de ahora, aunque se mande por la lista: si cambiaron las dos a la vez, una sola.
        account = hub.borrow_and_update().account.clone();
        let json = {
            let listing = rx.borrow_and_update();
            let event = Event {
                listing: &listing,
                account: account.as_ref(),
            };
            serde_json::to_string(&event).unwrap_or_default()
        };
        if socket.send(Message::Text(json.into())).await.is_err() {
            return;
        }
        loop {
            tokio::select! {
                r = rx.changed() => if r.is_err() { return } else { break },
                r = hub.changed() => {
                    if r.is_err() {
                        return;
                    }
                    // Vista (si no, `changed` volvería enseguida); la copia de arriba la relee.
                    if hub.borrow_and_update().account != account {
                        break;
                    }
                }
                msg = socket.recv() => match msg {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                    Some(Ok(_)) => break,
                },
            }
        }
    }
}

#[derive(Deserialize)]
struct TermQuery {
    #[serde(default = "driver")]
    role: Role,
    cols: Option<u16>,
    rows: Option<u16>,
}

fn driver() -> Role {
    Role::Driver
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Control {
    Resize { cols: u16, rows: u16 },
}

async fn ws_term(
    ws: WebSocketUpgrade,
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<TermQuery>,
) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    // El WebSocket sigue en otra tarea: se lleva el idioma de la petición.
    let lang = i18n::lang();
    ws.on_upgrade(move |socket| i18n::scope(lang, term(socket, st, s.id, q)))
}

/// Puente entre el navegador y el guardián: bytes en binario; control en JSON.
async fn term(mut socket: WebSocket, st: Arc<AppState>, id: String, q: TermQuery) {
    let hello = Hello {
        role: q.role,
        cols: q.cols.unwrap_or(80),
        rows: q.rows.unwrap_or(24),
    };
    let stream = match holder_connect(&st, &id, hello).await {
        Ok(s) => s,
        Err(_) => {
            let frame = axum::extract::ws::CloseFrame {
                code: 4004,
                reason: tr("la sesión no está en marcha").into(),
            };
            let _ = socket.send(Message::Close(Some(frame))).await;
            return;
        }
    };
    let (mut rd, mut wr) = crate::ipc::split(stream);
    loop {
        tokio::select! {
            frame = proto::read_frame(&mut rd) => match frame {
                Ok(Some(Frame::Output(b) | Frame::Snapshot(b))) => {
                    if socket.send(Message::Binary(b.into())).await.is_err() {
                        break;
                    }
                }
                Ok(Some(Frame::Exit(e))) => {
                    let msg = serde_json::json!({ "type": "exit", "code": e.code }).to_string();
                    let _ = socket.send(Message::Text(msg.into())).await;
                    st.refresh.notify_one();
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            },
            msg = socket.recv() => match msg {
                Some(Ok(Message::Binary(data))) => {
                    if proto::write_frame(&mut wr, &Frame::Input(data.to_vec())).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    if let Ok(Control::Resize { cols, rows }) = serde_json::from_str(text.as_str()) {
                        let _ = proto::write_frame(&mut wr, &Frame::Resize(Size { cols, rows })).await;
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
    let _ = socket.send(Message::Close(None)).await;
}

#[derive(Deserialize)]
struct LiveQuery {
    /// La conversación que tiene en caché el cliente; si ya no es la actual, se empieza de cero.
    sid: Option<String>,
    /// Hasta dónde tiene leída la transcripción.
    #[serde(default)]
    offset: u64,
    /// Al empezar de cero, solo los últimos N mensajes.
    limit: Option<usize>,
}

/// Los avisos que nido pone en la conversación (p. ej. «Claude resumió la conversación…»), en el
/// idioma de la petición. Lo demás es de Claude o tuyo: tal cual.
fn localize_chunk(v: &mut serde_json::Value) {
    for item in v["items"].as_array_mut().into_iter().flatten() {
        if item["kind"] == "notice"
            && let Some(t) = item["text"].as_str()
        {
            item["text"] = tr(t).into();
        }
    }
}

/// El plan que Claude pide aprobar: el fichero que nombra el menú (`~/.claude/plans/<nombre>.md`).
/// Solo se lee si es un `.md` dentro de una carpeta `plans`.
fn plan_text(home: &std::path::Path, m: &prompt::Menu) -> Option<String> {
    if m.kind != prompt::Kind::Plan {
        return None;
    }
    let hint = m.hint.as_deref()?;
    let token = hint
        .split(|c: char| c.is_whitespace() || c == '·')
        .find(|t| t.contains("/plans/") && t.ends_with(".md"))?;
    let path = match token.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(token),
    };
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || path.parent()?.file_name()? != "plans"
    {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    Some(text.chars().take(30_000).collect())
}

async fn ws_live(
    ws: WebSocketUpgrade,
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<LiveQuery>,
) -> Response {
    let s = match find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let lang = i18n::lang();
    ws.on_upgrade(move |socket| i18n::scope(lang, live(socket, st, s.id, q)))
}

/// Lo que la vista chat necesita, en cuanto cambia: los mensajes nuevos de la transcripción de
/// Claude y la pantalla actual (para la franja en vivo). Sustituye a preguntar cada 1,5 s.
async fn live(mut socket: WebSocket, st: Arc<AppState>, id: String, q: LiveQuery) {
    let limit = q.limit.unwrap_or(300);
    let mut sid = q.sid.clone();
    let mut offset = q.offset;
    let mut path: Option<PathBuf> = None;
    let mut last_len: Option<u64> = None;
    let mut first = true;

    let mut holder: Option<(crate::ipc::ReadHalf, crate::ipc::WriteHalf)> = None;
    let mut screen_due: Option<tokio::time::Instant> = Some(tokio::time::Instant::now());
    let mut screen_pending = false;
    let mut last_screen: Option<String> = None;
    // Lo que había en cola en el último `screen` mandado.
    let mut last_queued: Vec<String> = Vec::new();
    // La última AskUserQuestion de la transcripción: las vistas previas de sus opciones. Si se
    // sigue desde más allá de ella (`offset`), se busca una vez al ver una pregunta (`ask_looked`).
    let mut last_ask: Option<serde_json::Value> = None;
    let mut ask_looked = false;
    // Los apuntes de quién contestó (`by`) que ya se dijeron: los de antes de abrirse, no son
    // suyos.
    let mut by_seen = st.answers.last();

    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut n: u64 = 0;

    loop {
        tokio::select! {
            _ = tick.tick() => {
                n += 1;
                // Cada 250 ms: ¿ha crecido la transcripción (o cambió la conversación)?
                if first || n.is_multiple_of(5) {
                    let link = st.registry.lock().await.get(&id).and_then(|s| s.claude.clone());
                    if let Some(link) = link {
                        let mut reset = false;
                        if sid.as_deref() != Some(link.session_id.as_str()) {
                            // Otra conversación (/clear) o el cliente no tenía ninguna: de cero.
                            reset = sid.is_some();
                            sid = Some(link.session_id.clone());
                            offset = 0;
                            path = None;
                            last_len = None;
                        }
                        if path.is_none() {
                            let config = link
                                .config_dir
                                .clone()
                                .unwrap_or_else(|| claude::default_config_dir(&st.paths.home));
                            path = crate::transcript::find(&config, &link.session_id);
                        }
                        let len = path.as_ref().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len());
                        // Con la cola en pantalla, la transcripción puede apuntar lo encolado
                        // después de pintarlo: si cambia lo que hay en cola, se manda otra vez.
                        if len != last_len
                            && let Some(p) = path.clone()
                            && last_screen.as_deref().is_some_and(prompt::queue_shown)
                        {
                            let st2 = st.clone();
                            let queued = tokio::task::spawn_blocking(move || st2.queue_of(&p).0).await.unwrap_or_default();
                            // Como se mandó: los que se ven en la pantalla.
                            let queued = prompt::queued_on_screen(last_screen.as_deref().unwrap_or_default(), queued);
                            if queued != last_queued {
                                last_screen = None;
                                screen_due.get_or_insert_with(tokio::time::Instant::now);
                            }
                        }
                        if first || reset || len != last_len {
                            let chunk = match &path {
                                Some(p) => {
                                    let p = p.clone();
                                    let o = offset;
                                    tokio::task::spawn_blocking(move || crate::transcript::read_chunk(&p, o, Some(limit)))
                                        .await
                                        .ok()
                                        .and_then(Result::ok)
                                }
                                None => Some(crate::transcript::Chunk::default()),
                            };
                            if let Some(chunk) = chunk {
                                last_len = len;
                                if reset || chunk.reset {
                                    last_ask = None;
                                    ask_looked = false;
                                }
                                let ask = chunk.items.iter().rev().find_map(|i| match i {
                                    crate::transcript::ChatItem::Tool { name, ask: Some(a), .. }
                                        if name == "AskUserQuestion" => Some(a.clone()),
                                    _ => None,
                                });
                                if ask.is_some() {
                                    last_ask = ask;
                                    // La pregunta pudo salir en pantalla antes: otra vez, con ellas.
                                    last_screen = None;
                                    screen_due.get_or_insert_with(tokio::time::Instant::now);
                                }
                                let send = first || reset || chunk.reset || !chunk.items.is_empty() || !chunk.results.is_empty();
                                offset = chunk.offset;
                                if send {
                                    let mut v = serde_json::to_value(&chunk).unwrap_or_default();
                                    localize_chunk(&mut v);
                                    v["type"] = "chat".into();
                                    v["session_id"] = link.session_id.clone().into();
                                    v["reset"] = (reset || chunk.reset).into();
                                    if socket.send(Message::Text(v.to_string().into())).await.is_err() {
                                        return;
                                    }
                                }
                                first = false;
                            }
                        }
                    } else if first {
                        let msg = serde_json::json!({ "type": "chat", "session_id": null, "items": [], "results": [], "offset": 0, "reset": true, "truncated": false });
                        if socket.send(Message::Text(msg.to_string().into())).await.is_err() {
                            return;
                        }
                        first = false;
                    }
                    // La sesión pudo arrancar después: engancharse al guardián.
                    if holder.is_none() && launch::is_alive(&st.paths, &id) {
                        let hello = Hello { role: Role::Viewer, cols: 80, rows: 24 };
                        if let Ok(stream) = holder_connect(&st, &id, hello).await {
                            holder = Some(crate::ipc::split(stream));
                            screen_due = Some(tokio::time::Instant::now());
                        }
                    }
                }
                // Una privilegiada contestó su pregunta: la pantalla otra vez, aunque no cambie,
                // para decir quién (`by`).
                if st.answers.due(&id, by_seen, std::time::Instant::now()) {
                    last_screen = None;
                    screen_due.get_or_insert_with(tokio::time::Instant::now);
                }
                // La pantalla, agrupando los cambios rápidos.
                if let (Some(due), Some((_, wr))) = (screen_due, holder.as_mut())
                    && !screen_pending
                    && tokio::time::Instant::now() >= due
                {
                    let req = Frame::HistoryRequest(HistoryRequest {
                        all: false,
                        screen: true,
                        launch: None,
                        cursor: false,
                    });
                    if proto::write_frame(wr, &req).await.is_err() {
                        holder = None;
                    } else {
                        screen_pending = true;
                        screen_due = None;
                    }
                }
            }
            frame = async {
                match holder.as_mut() {
                    Some((rd, _)) => proto::read_frame(rd).await,
                    None => std::future::pending().await,
                }
            } => match frame {
                Ok(Some(Frame::Output(_) | Frame::Snapshot(_))) => {
                    // Algo cambió en la pantalla: pedirla dentro de 50 ms (si no está ya pedida).
                    screen_due.get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_millis(50));
                }
                Ok(Some(Frame::History(b))) => {
                    screen_pending = false;
                    let text = String::from_utf8_lossy(&b).into_owned();
                    if last_screen.as_deref() != Some(text.as_str()) {
                        // El aviso del clasificador del modo auto de una de utebo/ia no se enseña
                        // como pregunta: se quita (por si su Claude no dijo que esperaba, ver
                        // `scan`).
                        let notice = if prompt::classifier_notice(&text) {
                            st.registry
                                .lock()
                                .await
                                .get(&id)
                                .filter(|x| x.provider.is_some())
                                .map(|x| x.name.clone())
                        } else {
                            None
                        };
                        if let Some(name) = &notice {
                            st.watch_classifier_notice(&id, name);
                        }
                        // El menú que haya (preguntas, permisos…), para contestarlo con botones.
                        let mut menu = if notice.is_some() { None } else { prompt::parse(&text) };
                        if last_ask.is_none()
                            && !ask_looked
                            && menu.as_ref().is_some_and(|m| m.kind == prompt::Kind::Question)
                            && let Some(p) = path.clone()
                        {
                            ask_looked = true;
                            last_ask = tokio::task::spawn_blocking(move || crate::transcript::last_ask(&p))
                                .await
                                .ok()
                                .flatten();
                        }
                        if let (Some(m), Some(ask)) = (menu.as_mut(), last_ask.as_ref()) {
                            m.fill_previews(ask);
                        }
                        let mut menu_v = serde_json::to_value(&menu).unwrap_or_default();
                        // Para aprobar el plan, el plan en sí (el de la transcripción puede ser viejo).
                        if let Some(plan) = menu.as_ref().and_then(|m| plan_text(&st.paths.home, m)) {
                            menu_v["plan"] = plan.into();
                        }
                        // La siguiente petición que propone Claude, para mandarla con un botón.
                        let suggestion = if menu.is_none() { prompt::suggestion(&text) } else { None };
                        // Un servidor MCP pide confirmación o datos (con su formulario).
                        let form = prompt::form(&text);
                        // Subagentes y órdenes en segundo plano.
                        let background = prompt::background(&text).map(|b| background_json(&b));
                        // El modo de permisos, según el pie.
                        let mode = prompt::mode(&text);
                        // Lo que hay en cola, si Claude lo enseña (si no, nada: un Esc o algo que
                        // no se entienda en la transcripción no deja mensajes fantasma), y no más
                        // de los que enseña: los últimos.
                        let queued = match path.clone() {
                            Some(p) if prompt::queue_shown(&text) => {
                                let st2 = st.clone();
                                let queued = tokio::task::spawn_blocking(move || st2.queue_of(&p).0).await.unwrap_or_default();
                                prompt::queued_on_screen(&text, queued)
                            }
                            _ => Vec::new(),
                        };
                        let mut msg = serde_json::json!({ "type": "screen", "text": text, "menu": menu_v, "suggestion": suggestion, "form": form, "background": background, "mode": mode, "queued": queued });
                        // La primera pantalla tras contestar una privilegiada su pregunta: quién.
                        if let Some(by) = st.answers.by_for(&id, &mut by_seen, std::time::Instant::now()) {
                            msg["by"] = by.into();
                        }
                        if socket.send(Message::Text(msg.to_string().into())).await.is_err() {
                            return;
                        }
                        last_screen = Some(text);
                        last_queued = queued;
                    }
                }
                Ok(Some(Frame::Exit(_))) | Ok(None) | Err(_) => {
                    holder = None;
                    screen_pending = false;
                    let msg = serde_json::json!({ "type": "screen", "text": null, "mode": null, "queued": [] });
                    let _ = socket.send(Message::Text(msg.to_string().into())).await;
                    last_screen = None;
                    last_queued.clear();
                }
                Ok(Some(_)) => {}
            },
            msg = socket.recv() => match msg {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    /// Una sesión parada a medias porque su conversación era de otra cuenta se retoma una vez por
    /// parada, solo si es posterior al arranque (de nido o de la sesión), no mientras se está
    /// retomando y como mucho tres veces por hora.
    #[test]
    fn a_stop_by_another_account_is_resumed_once() {
        let now = 1_800_000_000_000;
        let since = now - 600_000;
        let at = now - 60_000;
        let none = AccountResumes::default();
        assert_eq!(other_account_resume_due(None, since, &none, now), None);
        assert_eq!(
            other_account_resume_due(Some(at), since, &none, now),
            Some(at)
        );
        // Ya retomada (bien o mal): no otra vez.
        let done = AccountResumes {
            last: Some(at),
            recent: vec![at + 1000],
            ..Default::default()
        };
        assert_eq!(other_account_resume_due(Some(at), since, &done, now), None);
        // Otra parada más tarde: sí.
        assert_eq!(
            other_account_resume_due(Some(at + 5000), since, &done, now),
            Some(at + 5000)
        );
        // Retomándola: no.
        let busy = AccountResumes {
            busy: true,
            ..Default::default()
        };
        assert_eq!(other_account_resume_due(Some(at), since, &busy, now), None);
        // De antes del arranque, o sin hora: no.
        assert_eq!(
            other_account_resume_due(Some(since - 1), since, &none, now),
            None
        );
        assert_eq!(other_account_resume_due(Some(0), since, &none, now), None);
        // Tres en la última hora: no más; las de hace más de una hora no cuentan.
        let many = AccountResumes {
            last: Some(at - 1),
            recent: vec![now - 50_000, now - 40_000, now - 30_000],
            ..Default::default()
        };
        assert_eq!(other_account_resume_due(Some(at), since, &many, now), None);
        let old = AccountResumes {
            last: Some(at - 1),
            recent: vec![now - 4_000_000, now - 40_000, now - 30_000],
            ..Default::default()
        };
        assert_eq!(
            other_account_resume_due(Some(at), since, &old, now),
            Some(at)
        );
    }

    /// El aviso de una pregunta de la cuenta que nido no sabe contestar cabe entero en un aviso.
    #[test]
    fn the_unknown_account_question_is_told_whole() {
        let said = unknown_account_said("utebo-web");
        assert!(said.starts_with("utebo-web: Claude pregunta de qué cuenta"));
        assert_eq!(alert_text(&said).as_deref(), Some(said.as_str()));
    }

    /// Las sesiones de utebo/ia (en `~/.claude-ia`) no son de la cuenta de Claude: ni avisan de
    /// su límite ni las toca el cambio de cuenta.
    #[test]
    fn utebo_sessions_are_not_of_the_claude_account() {
        let home = std::path::Path::new("/h");
        let link = |dir: Option<PathBuf>| ClaudeLink {
            session_id: "s".into(),
            config_dir: dir,
            account: None,
            inside_shell: false,
        };
        assert!(default_account(&link(None), home));
        assert!(default_account(&link(Some("/h/.claude".into())), home));
        assert!(!default_account(
            &link(Some(crate::utebo::config_dir(home))),
            home
        ));
        // Por su marca, aunque su perfil fuera el de siempre.
        let mut s = Session {
            id: "aaaa1111".into(),
            name: "ia".into(),
            cwd: "/w".into(),
            argv: vec!["claude".into()],
            env: vec![],
            autostart: false,
            created: 0,
            claude: Some(link(None)),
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
        assert_eq!(claude_account(&s, home), Some(link(None)));
        s.provider = Some(crate::utebo::Provider::Utebo {
            model: "glm".into(),
        });
        assert_eq!(claude_account(&s, home), None);
    }

    /// Lo que corre en `apply_group` entre la primera mirada a `board_kids` y la baja en
    /// `phones`.
    type ApplyGroupHook = Box<dyn Fn(&AppState)>;

    thread_local! {
        /// El gancho de `apply_group` (las pruebas son de un solo hilo: el mismo que la llama).
        static APPLY_GROUP_HOOK: std::cell::RefCell<Option<ApplyGroupHook>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn run_apply_group_hook(st: &AppState) {
        APPLY_GROUP_HOOK.with(|h| {
            if let Some(f) = h.borrow().as_ref() {
                f(st);
            }
        });
    }

    fn set_apply_group_hook(f: ApplyGroupHook) {
        APPLY_GROUP_HOOK.with(|h| *h.borrow_mut() = Some(f));
    }

    #[test]
    fn a_stop_time_from_before_the_last_run_is_forgotten() {
        let since = crate::mcp_api::since;
        // Parada mientras nido miraba: su hora.
        assert_eq!(stop_time(0, false, true, 1_000), 1_000);
        assert_eq!(stop_time(1_000, false, false, 2_000), 1_000);
        // Vuelve a estar en marcha: esa hora ya no vale.
        let t1 = stop_time(1_000, true, false, 3_000);
        assert_eq!(t1, 0);
        // Se para sin que nido lo vea (p. ej. mientras se reiniciaba): no se sabe, no la de antes.
        let after = stop_time(t1, false, false, 4_000);
        assert_eq!(since(false, None, after), None);
    }

    // ---------- El enlace del QR de `nido pair` ----------

    #[test]
    fn the_pair_code_is_encoded_like_encode_uri_component() {
        // Lo que no toca `encodeURIComponent` pasa tal cual.
        let keep = "AZaz09-_.!~*'()";
        assert_eq!(encode_uri_component(keep), keep);
        assert_eq!(
            encode_uri_component("nido://pair?k=a+b/c=&x=1 2#ñ"),
            "nido%3A%2F%2Fpair%3Fk%3Da%2Bb%2Fc%3D%26x%3D1%202%23%C3%B1"
        );
    }

    #[test]
    fn the_pair_link_goes_to_the_hub_web_with_the_code_after_the_hash() {
        let uri = "nido://pair?k=a+b";
        let want = "https://hub.example.org/app#nido=nido%3A%2F%2Fpair%3Fk%3Da%2Bb";
        assert_eq!(pair_link("https://hub.example.org", uri), want);
        assert_eq!(pair_link("https://hub.example.org/", uri), want);
        // Con una ruta, la web cuelga de ella.
        assert_eq!(
            pair_link("https://hub.example.org/nido/", uri),
            "https://hub.example.org/nido/app#nido=nido%3A%2F%2Fpair%3Fk%3Da%2Bb"
        );
    }

    /// Lo que contesta `POST /api/v1/pair` (con `days` o sin él).
    async fn pair_reply(st: &Arc<AppState>, days: Option<u64>) -> serde_json::Value {
        let body = days.map(|d| Json(PairReq { days: Some(d) }));
        let r = api_pair(State(st.clone()), body).await;
        assert_eq!(r.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn pair_gives_a_link_only_with_the_hub() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, Launcher::Detached, None, true).unwrap();

        // Sin hub: ni `link` ni `hub`.
        let r = pair_reply(&st, None).await;
        assert!(r["uri"].as_str().unwrap().starts_with("nido://pair?"));
        assert!(r.get("link").is_none(), "{r}");
        assert_eq!(r["hub"], serde_json::Value::Null);

        // Conectado al hub: el enlace a su web, con el código de esta misma respuesta.
        st.hub.status.send_modify(|s| {
            s.url = Some("wss://hub.example.org/nido".into());
            s.id = Some("este".into());
            s.connected = true;
        });
        for days in [None, Some(3)] {
            let r = pair_reply(&st, days).await;
            let uri = r["uri"].as_str().unwrap();
            let link = r["link"].as_str().unwrap();
            assert_eq!(link, pair_link("https://hub.example.org/nido", uri));
            assert!(
                link.starts_with("https://hub.example.org/nido/app#nido=nido%3A%2F%2Fpair%3F"),
                "{link}"
            );
            assert_eq!(r["reusable"], days.is_some());
        }

        // Si se cae la conexión, otra vez sin enlace.
        st.hub.status.send_modify(|s| s.connected = false);
        assert!(pair_reply(&st, None).await.get("link").is_none());
    }

    /// `expect` con un mensaje (o una propuesta, o un formulario): 400, sin buscar la sesión.
    #[tokio::test]
    async fn an_answer_with_expect_and_a_message_is_a_bad_request() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, Launcher::Detached, None, true).unwrap();
        let req: prompt::Request = serde_json::from_value(json!({
            "message": "hola", "expect": {"kind": "permission"}
        }))
        .unwrap();
        let r = api_answer(State(st.clone()), Path("no-existe".into()), Json(req)).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "expect only works with option or questions");
    }

    // ---------- El token de voz ----------

    /// Lo que contesta `POST /api/v1/voice/token` con ese bearer.
    async fn voice_reply(st: &Arc<AppState>, bearer: &str) -> (StatusCode, serde_json::Value) {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {bearer}").parse().unwrap(),
        );
        let r = api_voice_token(State(st.clone()), headers).await;
        let status = r.status();
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn only_a_paired_device_asks_for_a_voice_token() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, Launcher::Detached, Some("local".into()), true).unwrap();

        // El token de este equipo no vale: cada pedido tiene que ser de un dispositivo.
        let (status, body) = voice_reply(&st, "local").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["error"],
            "only a paired phone or browser can make a call"
        );

        // Un teléfono emparejado sí, pero sin hub no hay token.
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        let (status, body) = voice_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], "not connected to the hub");
    }

    /// Con el hub: lo que dé, tal cual (sin `req` ni `ok`), y cada error con su código. Un hub
    /// que no contesta (uno antiguo) es que no ofrece voz.
    #[tokio::test]
    async fn the_voice_token_answers_what_the_hub_says() {
        use hub::fake::Reply;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, Launcher::Detached, Some("local".into()), true).unwrap();
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        // Los pedidos van numerados desde 1: cada uno, una respuesta.
        let addr = hub::fake::hub(|req| {
            let fail = |error: &str| {
                Reply::Send(json!({ "voiced": { "req": req, "ok": false, "error": error } }))
            };
            match req {
                1 => Reply::Send(json!({ "voiced": {
                    "req": req, "ok": true, "token": "token-de-prueba", "expires": 3000,
                    "project": "proyecto", "location": "eu", "host": "voz.example",
                    "model": "modelo-voz",
                }})),
                2 => fail("límite de voz"),
                3 => fail("invalid_grant"),
                4 => fail("el hub no ofrece voz"),
                _ => Reply::Silent,
            }
        })
        .await;
        hub::fake::connect(&st.hub, st.clone(), addr).await;

        let (status, body) = voice_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "token": "token-de-prueba", "expires": 3000, "project": "proyecto",
                "location": "eu", "host": "voz.example", "model": "modelo-voz",
            })
        );
        let (status, body) = voice_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"], "voice limit reached");
        let (status, body) = voice_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"], "invalid_grant");
        let (status, body) = voice_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["error"], "the hub does not offer voice");
        // Un hub antiguo no contesta: lo mismo, al acabarse la espera (corta en las pruebas).
        let (status, body) = voice_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["error"], "the hub does not offer voice");
    }

    // ---------- La sesión del hub y la cuenta ----------

    /// Lo que contesta `POST /api/v1/hub/session` con ese bearer.
    async fn session_reply(st: &Arc<AppState>, bearer: &str) -> (StatusCode, serde_json::Value) {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {bearer}").parse().unwrap(),
        );
        let r = api_hub_session(State(st.clone()), headers).await;
        let status = r.status();
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn only_a_paired_device_asks_for_a_hub_session() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());

        // El token de este equipo no vale: la sesión va a nombre de un dispositivo.
        let (status, body) = session_reply(&st, "local").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["error"],
            "only a paired phone or browser can ask for a hub session"
        );

        // Un teléfono emparejado sí, pero sin hub no hay sesión.
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        let (status, body) = session_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], "not connected to the hub");
    }

    /// Con el hub: el vale, tal cual (sin `req` ni `ok`), pedido a nombre del dispositivo que
    /// llama; y cada error con su código. Un hub que no contesta (uno antiguo) no las ofrece.
    #[tokio::test]
    async fn the_hub_session_answers_what_the_hub_says() {
        use hub::fake::Reply;
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        // Cada pedido, una respuesta, por orden de llegada.
        let asked = std::sync::atomic::AtomicU64::new(0);
        let mut rec = hub::fake::recording(move |v| {
            let req = v.get("session")?["req"].clone();
            let fail = |error: &str| {
                Reply::Send(json!({ "sessioned": { "req": req, "ok": false, "error": error } }))
            };
            Some(
                match asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => Reply::Send(json!({ "sessioned": {
                        "req": req, "ok": true, "grant": "vale-de-prueba", "expires": 60000,
                    }})),
                    1 => fail("límite de sesiones"),
                    2 => fail("algo raro"),
                    3 => fail("el hub no ofrece sesiones"),
                    4 => Reply::Send(json!({ "sessioned": { "req": req, "ok": true } })),
                    _ => Reply::Silent,
                },
            )
        })
        .await;
        hub::fake::connect(&st.hub, st.clone(), rec.addr).await;

        let (status, body) = session_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "grant": "vale-de-prueba", "expires": 60000 }));
        // A nombre del dispositivo que la pidió.
        assert_eq!(rec.next("session").await["device"], json!(phone.id));

        let (status, body) = session_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"], "session limit reached");
        let (status, body) = session_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"], "algo raro");
        let (status, body) = session_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["error"], "the hub does not offer sessions");
        let (status, body) = session_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"], "the hub did not give the grant");
        // Un hub antiguo no contesta: lo mismo, al acabarse la espera (corta en las pruebas).
        let (status, body) = session_reply(&st, &phone.token).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["error"], "the hub does not offer sessions");
    }

    /// `GET /api/v1/info` lleva la cuenta del hub (`null` si no la hay), y la información de
    /// conexión de los dispositivos sale de lo mismo.
    #[tokio::test]
    async fn the_info_has_the_account() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let info = async || {
            let r = api_info(State(st.clone())).await;
            let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let v = info().await;
        assert_eq!(v.get("account"), Some(&serde_json::Value::Null), "{v}");
        assert_eq!(e2e::Host::account(&*st), None);

        let account = json!({ "name": "mirlo-sereno", "lang": "es" });
        st.hub
            .status
            .send_modify(|s| s.account = Some(account.clone()));
        assert_eq!(info().await["account"], account);
        assert_eq!(e2e::Host::account(&*st), Some(account));
        // Una cuenta anónima (sin nombre ni idioma aún) también es una cuenta.
        let anonymous = json!({ "name": null, "lang": null });
        st.hub
            .status
            .send_modify(|s| s.account = Some(anonymous.clone()));
        assert_eq!(info().await["account"], anonymous);
    }

    /// Por el router: sin token o con uno que no es de nadie, ni llega (401); con el de este
    /// equipo, 403; y cada dispositivo pide la sesión con su id.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_hub_session_route_goes_by_each_device() {
        use hub::fake::Reply;
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, first) = memory_server(tmp.path()).await;
        let second = st
            .phones
            .lock()
            .unwrap()
            .add(&[2u8; 32], "otro", None)
            .unwrap();
        // El vale lleva el id del dispositivo: así se ve que cada uno va con el suyo.
        let rec = hub::fake::recording(|v| {
            let s = v.get("session")?;
            Some(Reply::Send(json!({ "sessioned": {
                "req": s["req"], "ok": true,
                "grant": format!("vale-{}", s["device"].as_str().unwrap_or("nadie")),
                "expires": 60000,
            }})))
        })
        .await;
        hub::fake::connect(&st.hub, st.clone(), rec.addr).await;
        const PATH: &str = "/api/v1/hub/session";

        for bearer in ["", "no-es-de-nadie"] {
            let (code, _) = memory_call(addr, bearer, "POST", PATH, None).await;
            assert_eq!(code, 401, "«{bearer}»");
        }
        let (code, r) = memory_call(addr, "local", "POST", PATH, None).await;
        assert_eq!(
            (code, r["error"].as_str()),
            (
                403,
                Some("only a paired phone or browser can ask for a hub session")
            )
        );
        let first_id = st.phones.lock().unwrap().id_by_token(&first).unwrap();
        for (token, id) in [(&first, &first_id), (&second.token, &second.id)] {
            let (code, r) = memory_call(addr, token, "POST", PATH, None).await;
            assert_eq!(
                (code, r),
                (
                    200,
                    json!({ "grant": format!("vale-{id}"), "expires": 60000 })
                )
            );
        }
        assert_ne!(first_id, second.id);
    }

    /// El siguiente texto de `/api/v1/events`, o `None` si no llega ninguno en `wait`.
    async fn next_event<S>(ws: &mut S, wait: Duration) -> Option<serde_json::Value>
    where
        S: futures_util::Stream<
                Item = Result<
                    tokio_tungstenite::tungstenite::Message,
                    tokio_tungstenite::tungstenite::Error,
                >,
            > + Unpin,
    {
        use futures_util::StreamExt;
        loop {
            let m = tokio::time::timeout(wait, ws.next()).await.ok()??.unwrap();
            if let tokio_tungstenite::tungstenite::Message::Text(t) = m {
                return Some(serde_json::from_str(t.as_str()).unwrap());
            }
        }
    }

    /// Cada `Listing` de `/api/v1/events` lleva la cuenta (`null` sin ella), y cuando cambia la
    /// cuenta llega otro; lo demás del estado del hub (conectado o no) no manda nada.
    #[tokio::test]
    async fn the_events_carry_the_account() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, Launcher::Detached, None, true).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(st.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/events"))
            .await
            .unwrap();
        let long = Duration::from_secs(5);
        let short = Duration::from_millis(300);

        let first = next_event(&mut ws, long).await.expect("la primera lista");
        assert_eq!(
            first,
            json!({ "sessions": [], "folders": [], "account": null })
        );

        // Llega la cuenta: otra lista, con ella.
        let account = json!({ "name": "mirlo-sereno", "lang": "es" });
        st.hub
            .status
            .send_modify(|s| s.account = Some(account.clone()));
        let v = next_event(&mut ws, long).await.expect("con la cuenta");
        assert_eq!(v["account"], account);
        assert_eq!(v["sessions"], json!([]));

        // Conectado o no, o la misma cuenta otra vez: nada.
        st.hub.status.send_modify(|s| s.connected = true);
        assert_eq!(next_event(&mut ws, short).await, None);
        st.hub
            .status
            .send_modify(|s| s.account = Some(account.clone()));
        assert_eq!(next_event(&mut ws, short).await, None);

        // Las listas nuevas siguen llevándola.
        st.views.send_replace(Listing {
            sessions: vec![],
            folders: vec!["trabajo".into()],
        });
        let v = next_event(&mut ws, long).await.expect("otra lista");
        assert_eq!(v["folders"], json!(["trabajo"]));
        assert_eq!(v["account"], account);

        // Otro idioma: otra lista; y otro hub (sin cuenta), `null`.
        let en = json!({ "name": "mirlo-sereno", "lang": "en" });
        st.hub.status.send_modify(|s| s.account = Some(en.clone()));
        assert_eq!(next_event(&mut ws, long).await.unwrap()["account"], en);
        st.hub.status.send_modify(|s| s.account = None);
        assert_eq!(
            next_event(&mut ws, long).await.unwrap()["account"],
            serde_json::Value::Null
        );
    }

    // ---------- El grupo, las bajas y el hub ----------

    fn hub_state(dir: &std::path::Path) -> Arc<AppState> {
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        AppState::new(paths, Launcher::Detached, Some("local".into()), true).unwrap()
    }

    /// Lo que llega del grupo se avisa; sin hub, el aviso espera en el disco (también a un
    /// reinicio) y no se pierde.
    #[tokio::test]
    async fn arrivals_are_told_and_wait_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let now = crate::registry::now_ms();
        let theirs = crate::group::State {
            members: vec![crate::group::Member {
                id: "otro".into(),
                key: "k-otro".into(),
                name: "mac".into(),
                at: now,
                removed: false,
            }],
            devices: vec![crate::group::Device {
                key: "d1".into(),
                name: "tel".into(),
                at: now,
                removed: false,
                machine: "k-otro".into(),
            }],
            ..Default::default()
        };
        assert!(st.group.merge(&theirs));
        st.announce_arrivals().await;
        let pushed = st.paired_pushes.lock().unwrap().clone();
        assert_eq!(
            pushed,
            vec![
                "Equipo nuevo en el grupo: mac".to_owned(),
                "Dispositivo emparejado: tel en mac".to_owned(),
            ]
        );
        assert!(!st.can_push());
        let again = crate::notices::Pending::load(tmp.path().join("state/avisos-pendientes.json"));
        let waiting: Vec<String> = again.take().into_iter().map(|n| n.body).collect();
        assert_eq!(waiting, vec!["mac", "tel en mac"]);
        // Otra vez lo mismo: ya se conocía.
        st.group.merge(&theirs);
        st.announce_arrivals().await;
        assert_eq!(st.paired_pushes.lock().unwrap().len(), 2);
    }

    /// Al conectar (tras apuntarse con el id del hub) van los ids de los otros equipos; luego,
    /// cada vez que cambian, y solo entonces.
    #[tokio::test]
    async fn the_group_ids_go_to_the_hub_when_they_change() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        st.group.add_member("otro", "k-otro", "mac");
        let mut rec = hub::fake::recording(|_| None).await;
        spawn_group_hub(st.clone());
        hub::fake::connect(&st.hub, st.clone(), rec.addr).await;
        assert_eq!(rec.next("group").await["ids"], json!(["otro"]));
        assert_eq!(st.group.self_id().as_deref(), Some("este"), "apuntado");
        // Apuntarse pidió una sincronización; los cambios del grupo, no (no son de la conexión).
        tokio::time::timeout(Duration::from_secs(5), st.group_dirty.notified())
            .await
            .expect("apuntarse pide sincronizar");
        // Cambios que no tocan los ids (un nombre, un dispositivo): nada. Cada uno, a su tiempo,
        // para que el oyente los vea por separado.
        st.group.add_member("otro", "k-otro", "mac nuevo");
        rec.quiet("group", Duration::from_millis(300)).await;
        st.group.add_device(&[7u8; 32], "Firefox");
        rec.quiet("group", Duration::from_millis(300)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), st.group_dirty.notified())
                .await
                .is_err(),
            "un cambio del grupo no es una ronda más de sincronización"
        );
        // Un equipo más, y uno menos.
        st.group.add_member("aaa", "k-aaa", "linux");
        assert_eq!(rec.next("group").await["ids"], json!(["aaa", "otro"]));
        assert!(st.group.remove_member("otro"));
        assert_eq!(rec.next("group").await["ids"], json!(["aaa"]));
    }

    /// Al conectar, después del grupo, la lista de los dispositivos emparejados; al reconectar,
    /// otra vez, con lo que cambió mientras tanto y aunque no haya cambiado nada.
    #[tokio::test]
    async fn the_group_and_the_devices_go_again_on_reconnect() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        st.group.add_member("otro", "k-otro", "mac");
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        let mut rec = hub::fake::recording(|_| None).await;
        spawn_group_hub(st.clone());
        hub::fake::connect(&st.hub, st.clone(), rec.addr).await;
        // En este orden: el grupo y luego los dispositivos.
        let mut first = Vec::new();
        while first.len() < 2 {
            let v = rec.next_any().await;
            if v.get("group").is_some() || v.get("devices").is_some() {
                first.push(v);
            }
        }
        assert_eq!(first[0]["group"]["ids"], json!(["otro"]));
        assert_eq!(first[1]["devices"], json!({ "ids": [phone.id] }));

        // Sin conexión, un equipo más y un dispositivo menos: al reconectar, lo nuevo.
        let mut status = st.hub.status.subscribe();
        rec.tell(hub::fake::Tell::Hangup);
        tokio::time::timeout(Duration::from_secs(10), status.wait_for(|s| !s.connected))
            .await
            .unwrap()
            .unwrap();
        st.group.add_member("aaa", "k-aaa", "linux");
        assert_eq!(
            remove_phone(&st, &phone.id).status(),
            StatusCode::NO_CONTENT
        );
        rec.next("pub").await;
        assert_eq!(rec.next("group").await["ids"], json!(["aaa", "otro"]));
        assert_eq!(rec.next("devices").await, json!({ "ids": [] }));

        // Y sin cambios, también.
        rec.tell(hub::fake::Tell::Hangup);
        rec.next("pub").await;
        assert_eq!(rec.next("group").await["ids"], json!(["aaa", "otro"]));
        assert_eq!(rec.next("devices").await, json!({ "ids": [] }));
    }

    /// Si no se puede guardar la baja, el dispositivo ya ha salido de la memoria: el hub se
    /// entera igual.
    #[tokio::test]
    async fn a_removal_that_cannot_be_saved_still_tells_the_hub() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let mut rec = hub::fake::recording(|_| None).await;
        hub::fake::connect(&st.hub, st.clone(), rec.addr).await;
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        let web = st
            .phones
            .lock()
            .unwrap()
            .add(&[2u8; 32], "web", None)
            .unwrap();
        // El fichero temporal de `phones.json` es una carpeta: no se puede guardar.
        std::fs::create_dir_all(tmp.path().join("data").join("phones.json.tmp")).unwrap();
        assert_eq!(
            remove_phone(&st, &phone.id).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(rec.next("unsession").await, json!({ "device": phone.id }));
        st.group.add_device(&[2u8; 32], "web");
        st.group.remove_device(&web.key);
        st.apply_group();
        assert_eq!(rec.next("unsession").await, json!({ "device": web.id }));
        assert!(st.phones.lock().unwrap().list().is_empty());
    }

    /// Un dispositivo dado de baja aquí (`nido phones`, «Cerrar sesión») o porque el grupo lo
    /// quitó: el hub se entera, para borrar sus sesiones.
    #[tokio::test]
    async fn a_removed_device_loses_its_hub_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let mut rec = hub::fake::recording(|_| None).await;
        hub::fake::connect(&st.hub, st.clone(), rec.addr).await;
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        assert_eq!(
            remove_phone(&st, &phone.id).status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(rec.next("unsession").await, json!({ "device": phone.id }));
        // El que quita el grupo (en otro equipo), al aplicarlo aquí.
        let web = st
            .phones
            .lock()
            .unwrap()
            .add(&[2u8; 32], "web", None)
            .unwrap();
        st.group.add_device(&[2u8; 32], "web");
        st.group.remove_device(&web.key);
        st.apply_group();
        assert_eq!(rec.next("unsession").await, json!({ "device": web.id }));
        assert!(st.phones.lock().unwrap().list().is_empty());
        // Lo ya quitado no se vuelve a avisar: lo siguiente que llega es otra baja.
        st.apply_group();
        let third = st
            .phones
            .lock()
            .unwrap()
            .add(&[3u8; 32], "otro", None)
            .unwrap();
        assert_eq!(
            remove_phone(&st, &third.id).status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(rec.next("unsession").await, json!({ "device": third.id }));
    }

    // ---------- La clave del tablero al quitar ----------

    /// El llavero: la actual y cuántas retiradas.
    fn ring_of(st: &AppState) -> (String, usize) {
        let ring = st.group.board_keys();
        let current = ring.current().unwrap().kid.clone();
        let retired = ring.keys.iter().filter(|k| k.retired.is_some()).count();
        (current, retired)
    }

    /// Quitar un dispositivo (aquí, o él mismo con «Cerrar sesión») o un equipo cambia la clave
    /// del tablero: la nueva es la actual y la de antes queda retirada. Una vez por baja.
    #[tokio::test]
    async fn removing_a_device_or_a_machine_rotates_the_board_key() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let first = st.group.ensure_board_key().unwrap();
        let add = |n: u8| {
            st.group.add_device(&[n; 32], "tel");
            st.phones
                .lock()
                .unwrap()
                .add(&[n; 32], "tel", None)
                .unwrap()
        };
        let (phone, web) = (add(1), add(2));
        assert_eq!(
            remove_phone(&st, &phone.id).status(),
            StatusCode::NO_CONTENT
        );
        let (cur, retired) = ring_of(&st);
        assert_ne!(cur, first.kid);
        assert_eq!(retired, 1);
        // Otra vez el mismo: ya no está, no rota.
        assert_eq!(remove_phone(&st, &phone.id).status(), StatusCode::NOT_FOUND);
        assert_eq!(ring_of(&st), (cur.clone(), 1));
        // El que se sale solo (`DELETE /api/v1/phones/me`).
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", web.token).parse().unwrap(),
        );
        let r = api_remove_me(State(st.clone()), headers).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        let (cur2, retired) = ring_of(&st);
        assert_ne!(cur2, cur);
        assert_eq!(retired, 2);
        // Un equipo del grupo.
        st.group.add_member("otro", "k-otro", "mac");
        let r = api_group_remove(State(st.clone()), Path("otro".into())).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        let (cur3, retired) = ring_of(&st);
        assert_ne!(cur3, cur2);
        assert_eq!(retired, 3);
        let r = api_group_remove(State(st.clone()), Path("otro".into())).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(ring_of(&st), (cur3, 3));
    }

    /// De punta a punta: quitar un dispositivo rota la clave, la tarea del llavero lo recifra
    /// todo en el hub con la nueva (los bytes tal cual), y la vieja queda retirada (se quitará a
    /// los 30 días, sin objetos).
    #[tokio::test]
    async fn removing_a_device_ends_with_everything_recrypted() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let board = Arc::new(std::sync::Mutex::new(hub::fake::Board::default()));
        let rec = hub::fake::board(board.clone()).await;
        hub::fake::connect(&st.hub, st.clone(), rec.addr).await;
        let old = st.group.ensure_board_key().unwrap();
        let raw = |k: &crate::group::BoardKey| -> [u8; 32] {
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &k.key)
                .unwrap()
                .try_into()
                .unwrap()
        };
        let texts: Vec<(String, Vec<u8>)> = (1..=2u8)
            .map(|n| {
                let id = format!("{n:032x}");
                let text = format!(r#"{{"t":"project","name":"p{n}","futuro":true}}"#);
                (id, text.into_bytes())
            })
            .collect();
        for (id, text) in &texts {
            let blob = crate::board::seal(&raw(&old), id, text).unwrap();
            board.lock().unwrap().write(id, Some((&old.kid, &blob)));
        }
        // La copia, con un hueco corto entre escrituras (no los 6 s de verdad).
        let cache = crate::board::BoardCache::load_with(
            tmp.path().join("data/board-prueba.json"),
            st.hub.clone(),
            Duration::from_millis(50),
        );
        cache.sync().await.unwrap();
        st.group.add_device(&[1u8; 32], "tel");
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        assert_eq!(
            remove_phone(&st, &phone.id).status(),
            StatusCode::NO_CONTENT
        );
        let new = st.group.board_keys().current().cloned().unwrap();
        assert_ne!(new.kid, old.kid);
        crate::board::spawn_upkeep_with(cache.clone(), st.clone(), Duration::from_secs(3600));
        let wait = async {
            while !board
                .lock()
                .unwrap()
                .items
                .values()
                .all(|i| i.kid == new.kid)
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("todo recifrado");
        for (id, text) in &texts {
            let b = board.lock().unwrap();
            let blob = b.items[id].blob.clone().unwrap();
            assert_eq!(&crate::board::open(&raw(&new), id, &blob).unwrap(), text);
        }
        let ring = st.group.board_keys();
        let was = ring.keys.iter().find(|k| k.kid == old.kid).unwrap();
        assert!(was.retired.is_some(), "la vieja, retirada");
        assert_eq!(ring.current(), Some(&new));
    }

    /// Sin llavero (el tablero no se ha usado), quitar no crea ninguna clave: quien se va no
    /// tenía ninguna.
    #[tokio::test]
    async fn removing_without_board_keys_makes_none() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        st.group.add_device(&[1u8; 32], "tel");
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        assert_eq!(
            remove_phone(&st, &phone.id).status(),
            StatusCode::NO_CONTENT
        );
        assert!(st.group.snapshot().keys.is_empty());
    }

    /// Lo que quitó otro equipo, al llegar por el grupo (`apply_group`), no vuelve a rotar: ese
    /// ya rotó. Los dos acaban con el mismo llavero, con una sola clave nueva.
    #[tokio::test]
    async fn a_removal_from_another_machine_does_not_rotate_twice() {
        let (t1, t2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (hub_state(t1.path()), hub_state(t2.path()));
        a.group.ensure_board_key().unwrap();
        a.group.add_device(&[1u8; 32], "tel");
        b.group.merge(&a.group.snapshot());
        let phone = a
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        b.phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        assert_eq!(remove_phone(&a, &phone.id).status(), StatusCode::NO_CONTENT);
        assert!(b.group.merge(&a.group.snapshot()));
        b.apply_group();
        assert!(b.phones.lock().unwrap().list().is_empty(), "quitado aquí");
        assert_eq!(b.group.board_keys(), a.group.board_keys());
        assert_eq!(b.group.board_keys().keys.len(), 2);
    }

    // ---------- El llavero para los dispositivos (`GET /api/v1/board/keys`) ----------

    /// Un dispositivo emparejado aquí y apuntado en el grupo, como queda al emparejarse.
    fn board_device(st: &AppState, n: u8) -> crate::e2e::Phone {
        st.group.add_device(&[n; 32], "tel");
        st.phones
            .lock()
            .unwrap()
            .add(&[n; 32], "tel", None)
            .unwrap()
    }

    /// `GET /api/v1/board/keys` con ese token: el código, `Cache-Control` y el cuerpo.
    async fn board_keys_with(
        st: &Arc<AppState>,
        token: &str,
    ) -> (StatusCode, Option<String>, serde_json::Value) {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let r = api_board_keys(State(st.clone()), headers).await;
        let status = r.status();
        let cache = r
            .headers()
            .get(header::CACHE_CONTROL)
            .map(|v| v.to_str().unwrap().to_owned());
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, cache, serde_json::from_slice(&body).unwrap())
    }

    /// Un 403 que no lleva nada del llavero.
    fn denied_without_keys(code: StatusCode, body: &serde_json::Value) {
        assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body,
            &json!({"error": "only a paired phone or browser can get the board keys"})
        );
    }

    /// Un dispositivo emparejado recibe el llavero como dice el contrato: la actual por su `kid`
    /// y cada clave con `kid`, `key` (base64 estándar, 32 bytes) y `retired`. Sin caché.
    #[tokio::test]
    async fn a_paired_device_gets_the_board_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let phone = board_device(&st, 1);
        let key = st.group.ensure_board_key().unwrap();
        let (code, cache, body) = board_keys_with(&st, &phone.token).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(
            body,
            json!({
                "current": key.kid,
                "keys": [{"kid": key.kid, "key": key.key, "retired": false}],
            })
        );
        let raw = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            body["keys"][0]["key"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(raw.len(), 32);
        assert_eq!(crate::group::board_kid(&raw), key.kid);
    }

    /// Las retiradas que aún tienen secreto salen, con `retired: true` (el dispositivo las
    /// necesita para leer lo cifrado con ellas); las lápidas no. En orden de `kid`.
    #[tokio::test]
    async fn retired_keys_go_and_tombstones_do_not() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let phone = board_device(&st, 1);
        let gone = st.group.ensure_board_key().unwrap();
        let old = st.group.rotate_board_key().unwrap();
        let new = st.group.rotate_board_key().unwrap();
        assert!(st.group.drop_board_key(&gone.kid));
        let (code, _, body) = board_keys_with(&st, &phone.token).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let mut want = vec![
            json!({"kid": old.kid, "key": old.key, "retired": true}),
            json!({"kid": new.kid, "key": new.key, "retired": false}),
        ];
        want.sort_by(|a, b| a["kid"].as_str().cmp(&b["kid"].as_str()));
        assert_eq!(body, json!({"current": new.kid, "keys": want}));
        assert!(!body.to_string().contains(&gone.kid), "ni la lápida");
    }

    /// Ni el token de este equipo ni uno que no es de nadie: 403, sin claves, y no se crea
    /// ninguna.
    #[tokio::test]
    async fn only_a_paired_device_gets_the_board_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        board_device(&st, 1);
        for token in ["local", "no-es-de-nadie", ""] {
            let (code, _, body) = board_keys_with(&st, token).await;
            denied_without_keys(code, &body);
        }
        assert!(st.group.snapshot().keys.is_empty(), "no se crea ninguna");
        // Con una clave ya hecha, tampoco.
        st.group.ensure_board_key().unwrap();
        let (code, _, body) = board_keys_with(&st, "local").await;
        denied_without_keys(code, &body);
    }

    /// Por la API de verdad: la ruta está, y el token de este equipo no vale. Uno que no es de
    /// nadie ni llega: el guardián contesta 401 antes.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_board_keys_route() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, token) = memory_server(tmp.path()).await;
        st.group.add_device(&[1u8; 32], "tel");
        let (code, r) = memory_call(addr, &token, "GET", "/api/v1/board/keys", None).await;
        assert_eq!(code, 200, "{r}");
        let current = st.group.board_keys().current().unwrap().kid.clone();
        assert_eq!(r["current"], json!(current));
        let (code, r) = memory_call(addr, "local", "GET", "/api/v1/board/keys", None).await;
        assert_eq!(code, 403, "{r}");
        assert!(r.get("keys").is_none());
        let (code, _) = memory_call(addr, "nadie", "GET", "/api/v1/board/keys", None).await;
        assert_eq!(code, 401);
    }

    /// Quitado del grupo (desde otro equipo, p. ej.) pero con su token aún en `phones`, porque
    /// `apply_group` no ha corrido: 403, ni la clave de antes. Tampoco uno que nunca estuvo en
    /// el grupo.
    #[tokio::test]
    async fn a_device_removed_from_the_group_gets_no_board_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let phone = board_device(&st, 1);
        st.group.ensure_board_key().unwrap();
        assert_eq!(board_keys_with(&st, &phone.token).await.0, StatusCode::OK);
        assert!(st.group.remove_device(&phone.key));
        assert!(
            st.phones
                .lock()
                .unwrap()
                .id_by_token(&phone.token)
                .is_some()
        );
        let (code, _, body) = board_keys_with(&st, &phone.token).await;
        denied_without_keys(code, &body);
        // Solo en `phones`.
        let stray = st
            .phones
            .lock()
            .unwrap()
            .add(&[2u8; 32], "otro", None)
            .unwrap();
        let (code, _, body) = board_keys_with(&st, &stray.token).await;
        denied_without_keys(code, &body);
    }

    /// Con el llavero vacío, la primera petición crea la clave y la guarda (en el grupo y en el
    /// disco) antes de darla; la segunda da la misma.
    #[tokio::test]
    async fn the_first_request_makes_and_saves_the_board_key() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let phone = board_device(&st, 1);
        assert!(st.group.snapshot().keys.is_empty());
        let (code, _, first) = board_keys_with(&st, &phone.token).await;
        assert_eq!(code, StatusCode::OK, "{first}");
        let ring = st.group.board_keys();
        assert_eq!(ring.keys.len(), 1);
        let key = &ring.keys[0];
        assert_eq!(
            first,
            json!({
                "current": key.kid,
                "keys": [{"kid": key.kid, "key": key.key, "retired": false}],
            })
        );
        let saved = crate::group::Group::load(tmp.path().join("data/group.json"), [9u8; 32]);
        assert_eq!(saved.board_keys().current(), Some(key));
        let (code, _, second) = board_keys_with(&st, &phone.token).await;
        assert_eq!((code, second), (StatusCode::OK, first));
    }

    /// Si la clave nueva no se puede guardar, no se da: 503 sin ninguna clave, y el llavero
    /// sigue vacío.
    #[tokio::test]
    async fn a_board_key_that_cannot_be_saved_is_not_given() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let phone = board_device(&st, 1);
        // El temporal de `group.json` es una carpeta: no se puede guardar
        // (`sys::write_private_atomic` lo abre con `create_new` y no puede borrar una carpeta).
        std::fs::create_dir_all(tmp.path().join("data/group.json.tmp")).unwrap();
        let (code, _, body) = board_keys_with(&st, &phone.token).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(
            body,
            json!({"error": "the board key could not be saved; try again"})
        );
        assert!(st.group.snapshot().keys.is_empty());
    }

    /// Un teléfono que se volvía a emparejar como navegador y se cortó a medias (la clave ya en
    /// `browsers.json` y aún en `phones.json` y en el grupo): al arrancar sale de los
    /// dispositivos del grupo, con la clave del tablero rotada.
    #[tokio::test]
    async fn a_phone_half_turned_into_a_browser_leaves_the_group_on_start() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let phone = board_device(&st, 1);
        let key = st.group.ensure_board_key().unwrap();
        drop(st);
        let data = tmp.path().join("data");
        let mut browser: serde_json::Value =
            serde_json::from_slice(&std::fs::read(data.join("phones.json")).unwrap()).unwrap();
        browser[0]["id"] = "nuevo".into();
        browser[0]["token"] = "otro".into();
        browser[0]["scope"] = "browser".into();
        std::fs::write(data.join("browsers.json"), browser.to_string()).unwrap();
        let st = hub_state(tmp.path());
        let g = st.group.snapshot();
        assert!(
            g.devices.iter().any(|d| d.key == phone.key && d.removed),
            "{g:?}"
        );
        assert_ne!(st.group.board_keys().current().unwrap().kid, key.kid);
        let phones = st.phones.lock().unwrap();
        assert_eq!(phones.list().len(), 1);
        assert!(!phones.list()[0].scope.is_full());
    }

    /// Si no se puede apuntar en su `Phone` qué claves se le dan, no se le da ninguna: tras un
    /// reinicio, `apply_group` no sabría que tiene la actual.
    #[tokio::test]
    async fn board_keys_whose_note_cannot_be_saved_are_not_given() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let phone = board_device(&st, 1);
        let key = st.group.ensure_board_key().unwrap();
        // Como en `a_removal_that_cannot_be_saved_still_tells_the_hub`: `phones.json` no se
        // puede guardar.
        let blocker = tmp.path().join("data").join("phones.json.tmp");
        std::fs::create_dir_all(&blocker).unwrap();
        let (code, _, body) = board_keys_with(&st, &phone.token).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body.get("keys").is_none(), "{body}");
        std::fs::remove_dir(&blocker).unwrap();
        let (code, _, _) = board_keys_with(&st, &phone.token).await;
        assert_eq!(code, StatusCode::OK);
        let noted = crate::e2e::Phones::load(tmp.path().join("data/phones.json"));
        assert_eq!(noted.list()[0].board_kids, vec![key.kid]);
    }

    /// Tras rotar, lo apuntado es la nueva: la retirada se poda, porque ya no puede ser la
    /// actual.
    #[tokio::test]
    async fn the_noted_board_kids_follow_rotations() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let phone = board_device(&st, 1);
        st.group.ensure_board_key().unwrap();
        board_keys_with(&st, &phone.token).await;
        let new = st.group.rotate_board_key().unwrap();
        board_keys_with(&st, &phone.token).await;
        let noted = st.phones.lock().unwrap().list()[0].board_kids.clone();
        assert_eq!(noted, vec![new.kid]);
    }

    /// Quitado con el llavero vacío: 403, y no se crea ninguna clave.
    #[tokio::test]
    async fn a_removed_device_does_not_make_the_first_board_key() {
        let tmp = tempfile::tempdir().unwrap();
        let st = hub_state(tmp.path());
        let phone = board_device(&st, 1);
        assert!(st.group.remove_device(&phone.key));
        let (code, _, body) = board_keys_with(&st, &phone.token).await;
        denied_without_keys(code, &body);
        assert!(st.group.snapshot().keys.is_empty());
    }

    /// La segunda comprobación, la de la instantánea con que se contesta: con el dispositivo ya
    /// quitado en ella, nada, aunque haya claves; vivo, el llavero, y solo las activas cuentan
    /// como lo que tiene.
    #[test]
    fn board_keys_for_follow_the_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let g = crate::group::Group::load(tmp.path().join("group.json"), [9u8; 32]);
        g.add_device(&[1u8; 32], "tel");
        let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [1u8; 32]);
        assert_eq!(
            board_keys_for(&g.snapshot(), &key).err(),
            Some(KeysRefused::NoKey)
        );
        let old = g.ensure_board_key().unwrap();
        let new = g.rotate_board_key().unwrap();
        let ring = board_keys_for(&g.snapshot(), &key).unwrap();
        assert_eq!(ring.current, new.kid);
        assert_eq!(ring.keys.len(), 2);
        assert_eq!(ring.active_kids(), vec![new.kid.clone()]);
        assert!(ring.keys.iter().any(|k| k.kid == old.kid && k.retired));
        let alive = g.snapshot();
        g.remove_device(&key);
        assert_eq!(
            board_keys_for(&g.snapshot(), &key).err(),
            Some(KeysRefused::NotInGroup)
        );
        assert!(board_keys_for(&alive, &key).is_ok(), "la de antes, sí");
        assert_eq!(
            board_keys_for(&g.snapshot(), "otro").err(),
            Some(KeysRefused::NotInGroup)
        );
    }

    /// El hueco: con el llavero vacío, B quita a D (no hay qué rotar) y, antes de que A se
    /// entere, D le pide el llavero a A, que crea K1 y se la da. K1 es posterior a la baja, así
    /// que `rotation_due` no rotaría; al aplicar la baja, A ve que D tiene la actual y rota.
    #[tokio::test]
    async fn a_key_given_after_a_removal_elsewhere_is_rotated() {
        let (t1, t2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (hub_state(t1.path()), hub_state(t2.path()));
        let phone = board_device(&a, 1);
        b.group.merge(&a.group.snapshot());
        let (removed, rotated) = b.group.remove_device_rotating(&phone.key);
        assert!(removed && rotated.is_none(), "sin llavero, sin rotar");
        let (code, _, body) = board_keys_with(&a, &phone.token).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let k1 = body["current"].as_str().unwrap().to_owned();
        assert!(a.group.merge(&b.group.snapshot()));
        a.apply_group();
        assert!(a.phones.lock().unwrap().list().is_empty(), "quitado aquí");
        let ring = a.group.board_keys();
        let current = ring.current().unwrap();
        assert_ne!(current.kid, k1, "la que tiene D ya no es la actual");
        let was = ring.keys.iter().find(|k| k.kid == k1).unwrap();
        assert!(was.retired.is_some());
        // Y no vuelve a rotar.
        a.apply_group();
        assert_eq!(a.group.board_keys(), ring);
    }

    /// Lo mismo con una clave que ya había: D se la lleva de A después de que B lo quitara. Si B
    /// no pudo rotar, `rotation_due` lo cubre; aquí rotó pero A aún no tenía la nueva, y lo que
    /// D se lleva es la actual de A.
    #[tokio::test]
    async fn the_current_key_given_after_a_removal_elsewhere_is_rotated() {
        let (t1, t2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (hub_state(t1.path()), hub_state(t2.path()));
        let phone = board_device(&a, 1);
        let k0 = a.group.ensure_board_key().unwrap();
        b.group.merge(&a.group.snapshot());
        // B lo quita y rota; B le da la nueva a A, pero A le dio antes su llavero a D... con la
        // nueva ya dentro: D pidió después de que la rotación llegara y antes que la baja.
        let (_, rotated) = b.group.remove_device_rotating(&phone.key);
        let k2 = rotated.unwrap();
        let mut only_key = b.group.snapshot();
        only_key.devices = a.group.snapshot().devices;
        a.group.merge(&only_key);
        assert_eq!(a.group.board_keys().current(), Some(&k2));
        let (code, _, _) = board_keys_with(&a, &phone.token).await;
        assert_eq!(code, StatusCode::OK);
        assert!(a.group.merge(&b.group.snapshot()));
        a.apply_group();
        let ring = a.group.board_keys();
        assert_ne!(ring.current().unwrap().kid, k2.kid);
        assert_ne!(ring.current().unwrap().kid, k0.kid);
        assert_eq!(ring.keys.len(), 3);
    }

    /// Si la rotación por el hueco no se puede guardar, el dispositivo sale igual de `phones` y
    /// la rotación queda debida: el siguiente `apply_group` la hace.
    #[tokio::test]
    async fn a_rotation_for_a_removal_elsewhere_that_cannot_be_saved_is_retried() {
        let (t1, t2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (hub_state(t1.path()), hub_state(t2.path()));
        let phone = board_device(&a, 1);
        b.group.merge(&a.group.snapshot());
        b.group.remove_device_rotating(&phone.key);
        let (_, _, body) = board_keys_with(&a, &phone.token).await;
        let k1 = body["current"].as_str().unwrap().to_owned();
        assert!(a.group.merge(&b.group.snapshot()));
        // Como en `a_board_key_that_cannot_be_saved_is_not_given`.
        let blocker = t1.path().join("data/group.json.tmp");
        std::fs::create_dir_all(&blocker).unwrap();
        a.apply_group();
        assert!(a.phones.lock().unwrap().list().is_empty(), "quitado igual");
        assert_eq!(a.group.board_keys().current().unwrap().kid, k1);
        std::fs::remove_dir(&blocker).unwrap();
        a.apply_group();
        let ring = a.group.board_keys();
        assert_ne!(ring.current().unwrap().kid, k1, "rotada al reintentar");
        assert_eq!(ring.keys.len(), 2);
        a.apply_group();
        assert_eq!(a.group.board_keys(), ring, "una sola vez");
    }

    /// Quitarlo a mano aquí cuando el grupo ya traía su baja (sin aplicar aún): la baja no
    /// rota, porque ya estaba, pero se llevó la actual: se rota igual.
    #[tokio::test]
    async fn removing_here_a_device_already_removed_elsewhere_rotates_what_it_took() {
        let (t1, t2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (hub_state(t1.path()), hub_state(t2.path()));
        let phone = board_device(&a, 1);
        b.group.merge(&a.group.snapshot());
        b.group.remove_device_rotating(&phone.key);
        let (_, _, body) = board_keys_with(&a, &phone.token).await;
        let k1 = body["current"].as_str().unwrap().to_owned();
        assert!(a.group.merge(&b.group.snapshot()));
        assert_eq!(remove_phone(&a, &phone.id).status(), StatusCode::NO_CONTENT);
        let ring = a.group.board_keys();
        assert_ne!(ring.current().unwrap().kid, k1);
        assert_eq!(ring.keys.len(), 2);
        a.apply_group();
        assert_eq!(a.group.board_keys(), ring, "no rota otra vez");
    }

    /// La segunda mirada de `apply_group`: una petición con una instantánea de antes de la baja
    /// apunta la clave justo entre la primera mirada y la baja en `phones` (el gancho). Se ve
    /// con lo que se copia al quitarlo, y se rota.
    #[tokio::test]
    async fn a_note_between_the_two_looks_of_apply_group_is_seen() {
        let (t1, t2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (hub_state(t1.path()), hub_state(t2.path()));
        let phone = board_device(&a, 1);
        b.group.merge(&a.group.snapshot());
        b.group.remove_device_rotating(&phone.key);
        assert!(a.group.merge(&b.group.snapshot()));
        let id = phone.id.clone();
        let k1 = Arc::new(std::sync::Mutex::new(None));
        let seen = k1.clone();
        set_apply_group_hook(Box::new(move |st: &AppState| {
            let k = st.group.ensure_board_key().unwrap();
            st.phones
                .lock()
                .unwrap()
                .note_board_kids(&id, vec![k.kid.clone()], &[])
                .unwrap();
            *seen.lock().unwrap() = Some(k.kid);
        }));
        a.apply_group();
        APPLY_GROUP_HOOK.with(|h| *h.borrow_mut() = None);
        let k1 = k1.lock().unwrap().clone().expect("el gancho corrió");
        assert!(a.phones.lock().unwrap().list().is_empty());
        let ring = a.group.board_keys();
        assert_ne!(
            ring.current().unwrap().kid,
            k1,
            "rotada en la segunda mirada"
        );
        assert_eq!(ring.keys.len(), 2);
    }

    /// Lo que se debe de una rotación que no se pudo guardar se reintenta una vez por
    /// `apply_group`, aunque haya muchos dispositivos quitados, y no se rota si la actual ya no
    /// es la adeudada (otro equipo rotó entre medias).
    #[tokio::test]
    async fn an_owed_rotation_is_dropped_if_someone_else_rotated() {
        let (t1, t2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (hub_state(t1.path()), hub_state(t2.path()));
        let phone = board_device(&a, 1);
        b.group.merge(&a.group.snapshot());
        b.group.remove_device_rotating(&phone.key);
        let (_, _, body) = board_keys_with(&a, &phone.token).await;
        let k1 = body["current"].as_str().unwrap().to_owned();
        assert!(a.group.merge(&b.group.snapshot()));
        let blocker = t1.path().join("data/group.json.tmp");
        std::fs::create_dir_all(&blocker).unwrap();
        a.apply_group();
        std::fs::remove_dir(&blocker).unwrap();
        assert_eq!(a.group.board_keys().current().unwrap().kid, k1, "debida");
        // Otro equipo rota antes del reintento.
        let other = a.group.rotate_board_key().unwrap();
        a.apply_group();
        let ring = a.group.board_keys();
        assert_eq!(ring.current(), Some(&other), "no rota de más");
        assert_eq!(ring.keys.len(), 2);
    }

    /// Una baja normal, que llega con su rotación: D tenía la de antes, no la nueva. No se rota
    /// otra vez: los dos acaban con el mismo llavero, con dos claves.
    #[tokio::test]
    async fn a_removal_with_its_rotation_does_not_rotate_twice() {
        let (t1, t2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (hub_state(t1.path()), hub_state(t2.path()));
        let phone = board_device(&a, 1);
        a.group.ensure_board_key().unwrap();
        let (code, _, _) = board_keys_with(&a, &phone.token).await;
        assert_eq!(code, StatusCode::OK);
        b.group.merge(&a.group.snapshot());
        let (removed, rotated) = b.group.remove_device_rotating(&phone.key);
        assert!(removed && rotated.is_some());
        assert!(a.group.merge(&b.group.snapshot()));
        a.apply_group();
        assert!(a.phones.lock().unwrap().list().is_empty());
        assert_eq!(a.group.board_keys(), b.group.board_keys());
        assert_eq!(a.group.board_keys().keys.len(), 2);
    }

    // ---------- La memoria de la voz ----------

    /// Un nido con la API escuchando en loopback, como la escucha interna a la que van los flujos
    /// del túnel cifrado, y un teléfono emparejado (su token).
    async fn memory_server(dir: &std::path::Path) -> (Arc<AppState>, std::net::SocketAddr, String) {
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, Launcher::Detached, Some("local".into()), true).unwrap();
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", None)
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(st.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (st, addr, phone.token)
    }

    /// Una petición con ese bearer (sin `Accept-Language`: en inglés, salvo `lang`).
    async fn memory_call(
        addr: std::net::SocketAddr,
        bearer: &str,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> (u16, serde_json::Value) {
        memory_call_in(addr, bearer, method, path, body, None).await
    }

    async fn memory_call_in(
        addr: std::net::SocketAddr,
        bearer: &str,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
        lang: Option<&'static str>,
    ) -> (u16, serde_json::Value) {
        let (bearer, method, path) = (bearer.to_owned(), method.to_owned(), path.to_owned());
        tokio::task::spawn_blocking(move || {
            let headers: Vec<(&str, &str)> =
                lang.map(|l| ("Accept-Language", l)).into_iter().collect();
            crate::client::Api {
                addr,
                token: Some(bearer),
            }
            .request_with(
                &method,
                &path,
                body.as_ref(),
                &headers,
                Some(Duration::from_secs(30)),
            )
            .unwrap()
        })
        .await
        .unwrap()
    }

    /// Las horas (`at`) a 0, tras ver que son números: lo demás se compara tal cual.
    fn without_times(mut v: serde_json::Value) -> serde_json::Value {
        fn walk(v: &mut serde_json::Value) {
            match v {
                serde_json::Value::Object(m) => {
                    if let Some(at) = m.get_mut("at") {
                        assert!(at.is_u64(), "{at}");
                        *at = json!(0);
                    }
                    m.values_mut().for_each(walk);
                }
                serde_json::Value::Array(a) => a.iter_mut().for_each(walk),
                _ => {}
            }
        }
        walk(&mut v);
        v
    }

    /// Las rutas de la memoria, con un cuerpo que valdría.
    fn memory_routes() -> Vec<(&'static str, &'static str, Option<serde_json::Value>)> {
        vec![
            ("GET", "/api/v1/voice/memory", None),
            ("DELETE", "/api/v1/voice/memory", None),
            (
                "POST",
                "/api/v1/voice/memory/notes",
                Some(json!({"text": "hola"})),
            ),
            ("DELETE", "/api/v1/voice/memory/notes/1", None),
            (
                "POST",
                "/api/v1/voice/memory/calls",
                Some(json!({"id": "c1", "kind": "resumen", "text": "hola"})),
            ),
            ("POST", "/api/v1/voice/consultas", None),
        ]
    }

    /// Como el token de voz: el token de este equipo no vale, ni con un cuerpo que no se entiende
    /// (se mira quién pide antes que lo que pide), y no se toca nada: ni la nota que se borra,
    /// que existe.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_paired_device_uses_the_voice_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, _) = memory_server(tmp.path()).await;
        let id = st.voice_memory.add_note("guardada").unwrap();
        let file = st.paths.state.join("voice-memory.json");
        let before = std::fs::read(&file).unwrap();
        let denied = "only a paired phone or browser can use the voice memory";
        for (method, path, body) in memory_routes() {
            let path = path.replace("/notes/1", &format!("/notes/{id}"));
            for body in [body.clone(), Some(json!("no es lo que se espera"))] {
                let (code, r) = memory_call(addr, "local", method, &path, body).await;
                assert_eq!(
                    (code, r["error"].as_str()),
                    (403, Some(denied)),
                    "{method} {path}"
                );
            }
        }
        // Sin token, ni llega: el guardián.
        let (code, _) = memory_call(addr, "", "GET", "/api/v1/voice/memory", None).await;
        assert_eq!(code, 401);
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }

    /// Cada ruta, con sus códigos, y lo que enseña `GET`.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_voice_memory_api() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, phone) = memory_server(tmp.path()).await;
        let call = |method: &'static str, path: &'static str, body: Option<serde_json::Value>| {
            let phone = phone.clone();
            async move { memory_call(addr, &phone, method, path, body).await }
        };
        const MEMORY: &str = "/api/v1/voice/memory";
        const NOTES: &str = "/api/v1/voice/memory/notes";
        const CALLS: &str = "/api/v1/voice/memory/calls";

        // Vacía.
        let (code, r) = call("GET", MEMORY, None).await;
        assert_eq!((code, r), (200, json!({"notes": [], "calls": []})));

        // Las notas.
        // Con ids al azar, de hasta nueve cifras (no chocan con los de otros equipos).
        let (code, r) = call("POST", NOTES, Some(json!({"text": "  hola  "}))).await;
        assert_eq!(code, 200);
        let first = r["id"].as_u64().unwrap();
        let (code, r) = call("POST", NOTES, Some(json!({"text": "segunda"}))).await;
        assert_eq!(code, 200);
        let second = r["id"].as_u64().unwrap();
        assert_ne!(first, second);
        assert!(
            [first, second]
                .iter()
                .all(|id| (1..1_000_000_000).contains(id))
        );
        let (code, r) = call("POST", NOTES, Some(json!({"text": " \n "}))).await;
        assert_eq!(
            (code, r["error"].as_str()),
            (400, Some("the note is empty"))
        );
        for body in [json!({}), json!({"text": 3}), json!("hola")] {
            let (code, r) = call("POST", NOTES, Some(body.clone())).await;
            assert_eq!(code, 400, "{body}: {r}");
            assert!(r["error"].as_str().is_some(), "{r}");
        }
        let (code, _) =
            memory_call(addr, &phone, "DELETE", &format!("{NOTES}/{first}"), None).await;
        assert_eq!(code, 204);
        for gone in [first.to_string().as_str(), "0", "abc", "-1"] {
            let path = format!("{NOTES}/{gone}");
            let (code, r) = memory_call(addr, &phone, "DELETE", &path, None).await;
            assert_eq!(
                (code, r["error"].as_str()),
                (404, Some("no such note")),
                "{gone}"
            );
        }
        // En español, si se pide.
        let (code, r) = memory_call_in(
            addr,
            &phone,
            "DELETE",
            &format!("{NOTES}/{first}"),
            None,
            Some("es"),
        )
        .await;
        assert_eq!((code, r["error"].as_str()), (404, Some("no hay esa nota")));

        // Las llamadas: la bitácora, el resumen que la sustituye y la bitácora tardía que no lo
        // pisa.
        let put = |kind: &str, text: &str| Some(json!({"id": "c1", "kind": kind, "text": text}));
        let (code, _) = call("POST", CALLS, put("bitácora", "dijo hola")).await;
        assert_eq!(code, 204);
        let (code, _) = call("POST", CALLS, put("resumen", "el resumen")).await;
        assert_eq!(code, 204);
        let (code, _) = call("POST", CALLS, put("bitácora", "tarde")).await;
        assert_eq!(code, 204);
        // Sin tilde también vale (y tampoco lo pisa).
        let (code, _) = call("POST", CALLS, put("bitacora", "más tarde")).await;
        assert_eq!(code, 204);
        let unknown = "kind must be “resumen” or “bitácora”";
        for kind in ["otro", "", "Resumen", "BITÁCORA"] {
            let (code, r) = call("POST", CALLS, put(kind, "x")).await;
            assert_eq!((code, r["error"].as_str()), (400, Some(unknown)), "{kind}");
        }
        for body in [
            json!({"id": "c2", "text": "x"}),
            json!({"id": "c2", "kind": 1, "text": "x"}),
            json!({"kind": "resumen", "text": "x"}),
            json!({"id": "c2", "kind": "resumen"}),
        ] {
            let (code, r) = call("POST", CALLS, Some(body.clone())).await;
            assert_eq!(code, 400, "{body}: {r}");
        }
        let (code, r) = call(
            "POST",
            CALLS,
            Some(json!({"id": "mal id", "kind": "resumen", "text": "x"})),
        )
        .await;
        assert_eq!(code, 400);
        assert!(
            r["error"].as_str().unwrap().starts_with("invalid call id"),
            "{r}"
        );
        let (code, r) = call(
            "POST",
            CALLS,
            Some(json!({"id": "c2", "kind": "resumen", "text": "  "})),
        )
        .await;
        assert_eq!(
            (code, r["error"].as_str()),
            (400, Some("the text is empty"))
        );

        // Todo junto, sin nada de más (ni `next_note`).
        let (code, r) = call("GET", MEMORY, None).await;
        assert_eq!(code, 200);
        assert_eq!(
            without_times(r),
            json!({
                "notes": [{"id": second, "text": "segunda", "at": 0}],
                "calls": [{"id": "c1", "at": 0, "kind": "resumen", "text": "el resumen"}],
            })
        );

        // El handle para retomar lo guarda el hub, no nido: esa ruta no existe.
        for method in ["PUT", "DELETE", "GET"] {
            let (code, _) = call(method, "/api/v1/voice/memory/resume", None).await;
            assert_eq!(code, 404, "{method}");
        }

        // Olvidarla entera (en todos los equipos del grupo, al juntar).
        let (code, _) = call("DELETE", MEMORY, None).await;
        assert_eq!(code, 204);
        let (code, r) = call("GET", MEMORY, None).await;
        assert_eq!((code, r), (200, json!({"notes": [], "calls": []})));
        let raw: serde_json::Value = serde_json::from_slice(
            &std::fs::read(st.paths.state.join("voice-memory.json")).unwrap(),
        )
        .unwrap();
        assert!(raw["cleared_at"].as_u64().unwrap() > 0, "{raw}");
    }

    /// Lo que se apunta al no poder juntar la memoria de la voz con otro equipo.
    #[test]
    fn what_is_said_when_the_voice_memory_cannot_be_joined() {
        // Lo normal (apagado, sin conexión o un nido de antes), nada.
        for (code, e) in [
            (502, e2e::NO_PEER),
            (404, "no hay ninguna herramienta \"voice_memory\""),
            (501, "este equipo no atiende peticiones de otros"),
            (400, "«voice_memory» no se puede pedir desde otro equipo"),
        ] {
            assert_eq!(memory_sync_message("Mac", code, e), None, "{code} {e}");
        }
        // Otro 400 (lo que se manda no se entiende allí), sí.
        assert_eq!(
            memory_sync_message("Mac", 400, "petición no válida: x").as_deref(),
            Some("no se pudo juntar la memoria de la voz con Mac: petición no válida: x")
        );
        // El 409 de la hora de la petición: el reloj.
        let skew = memory_sync_message("Mac", 409, "petición caducada o repetida").unwrap();
        assert!(skew.contains("reloj"), "{skew}");
        assert!(memory_sync_message("Mac", 500, "disco lleno").is_some());
        assert!(memory_sync_message("Mac", 0, "respuesta no válida del otro equipo: x").is_some());
    }

    /// Como mucho una vez cada hora por equipo: lo dicho de uno no calla a otro.
    #[test]
    fn memory_sync_failures_are_said_once_an_hour_per_machine() {
        let said = std::sync::Mutex::new(std::collections::HashMap::new());
        let t0 = std::time::Instant::now();
        assert!(memory_sync_say_now(&said, "mac", t0));
        assert!(!memory_sync_say_now(
            &said,
            "mac",
            t0 + Duration::from_secs(60)
        ));
        assert!(memory_sync_say_now(
            &said,
            "wsl",
            t0 + Duration::from_secs(60)
        ));
        assert!(memory_sync_say_now(
            &said,
            "mac",
            t0 + Duration::from_secs(3601)
        ));
    }

    /// Lo que se espera antes de juntar la memoria al conectar o al cambiar el grupo: al azar,
    /// de 0 a 10 s, para que los equipos no lo hagan todos a la vez.
    #[test]
    fn the_wait_before_joining_the_memory_is_random() {
        let waits: std::collections::HashSet<Duration> =
            (0..50).map(|_| memory_sync_jitter()).collect();
        assert!(waits.iter().all(|w| *w <= MEMORY_SYNC_JITTER), "{waits:?}");
        assert!(waits.len() > 1, "{waits:?}");
    }

    /// Un nido en `dir/name`, sin hub (a los demás equipos se llega con `set_peer_link`).
    fn plain_state(dir: &std::path::Path, name: &str) -> Arc<AppState> {
        let dir = dir.join(name);
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.clone(),
            server: None,
        };
        AppState::new(paths, Launcher::Detached, None, true).unwrap()
    }

    /// La memoria de la voz se copia a los demás equipos del grupo por el canal entre nidos
    /// (`voice_memory`), en los dos sentidos; un nido de antes, que no la conoce, no rompe nada.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_voice_memory_is_copied_to_the_other_machines() {
        use crate::voice_memory::{CallKind, SYNC_METHOD};
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (plain_state(tmp.path(), "a"), plain_state(tmp.path(), "b"));
        a.group.add_member("b-id", "YmJi", "B");
        let me_a = crate::group::Member {
            id: "a-id".into(),
            key: "YWFh".into(),
            name: "A".into(),
            at: 1,
            removed: false,
        };
        let (to_b, from_a) = (b.clone(), me_a.clone());
        assert!(a.set_peer_link(Box::new(move |_, method, params| {
            let (b, me) = (to_b.clone(), from_a.clone());
            Box::pin(async move { crate::mcp_api::peer_call(&b, &me, &method, params).await })
        })));
        let id = a.voice_memory.add_note("en A").unwrap();
        b.voice_memory
            .put_call("c1", CallKind::Resumen, "en B")
            .unwrap();
        a.sync_voice_memory().await;
        let mem = a.voice_memory.get().unwrap();
        assert_eq!(mem, b.voice_memory.get().unwrap());
        assert_eq!(mem.notes[0].id, id);
        assert_eq!(mem.calls[0].text, "en B");
        // Lo que no se entiende, 400.
        let bad = crate::mcp_api::peer_call(&b, &me_a, SYNC_METHOD, json!({"items": 5})).await;
        assert_eq!(bad.unwrap_err().0, 400);

        // Un nido de antes: no se copia nada y aquí no cambia nada.
        let c = plain_state(tmp.path(), "c");
        c.group.add_member("viejo-id", "b2xk", "Viejo");
        assert!(c.set_peer_link(Box::new(|_, method, _| {
            Box::pin(async move {
                Err((
                    400,
                    format!("«{method}» no se puede pedir desde otro equipo"),
                ))
            })
        })));
        c.voice_memory.add_note("en C").unwrap();
        let file = c.paths.state.join("voice-memory.json");
        let before = std::fs::read(&file).unwrap();
        c.sync_voice_memory().await;
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }

    /// Un cuerpo enorme ni se lee (413); el de un texto de llamada largo y escapado, sí.
    #[tokio::test(flavor = "multi_thread")]
    async fn memory_bodies_have_a_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let (_st, addr, phone) = memory_server(tmp.path()).await;
        let huge = "x".repeat(MEMORY_BODY);
        for (method, path, body) in [
            (
                "POST",
                "/api/v1/voice/memory/notes",
                json!({ "text": huge }),
            ),
            (
                "POST",
                "/api/v1/voice/memory/calls",
                json!({"id": "c1", "kind": "resumen", "text": huge}),
            ),
        ] {
            let (code, _) = memory_call(addr, &phone, method, path, Some(body)).await;
            assert_eq!(code, 413, "{method} {path}");
        }
        // 4000 letras de dos bytes, cada una tras un carácter de control (6 bytes en JSON).
        let long = json!({"id": "largo", "kind": "resumen", "text": "\u{1}ñ".repeat(4000)});
        assert!(long.to_string().len() > 30 * 1024);
        let (code, r) = memory_call(
            addr,
            &phone,
            "POST",
            "/api/v1/voice/memory/calls",
            Some(long),
        )
        .await;
        assert_eq!(code, 204, "{r}");
        let (_, r) = memory_call(addr, &phone, "GET", "/api/v1/voice/memory", None).await;
        assert_eq!(r["calls"][0]["text"], "ñ".repeat(4000));
    }

    /// La nota 51 no cabe (409) hasta que se olvide alguna.
    #[tokio::test(flavor = "multi_thread")]
    async fn fifty_notes_and_no_more() {
        let tmp = tempfile::tempdir().unwrap();
        let (_st, addr, phone) = memory_server(tmp.path()).await;
        const NOTES: &str = "/api/v1/voice/memory/notes";
        let mut ids = vec![];
        for i in 1..=50u64 {
            let body = json!({ "text": format!("nota {i}") });
            let (code, r) = memory_call(addr, &phone, "POST", NOTES, Some(body)).await;
            assert_eq!(code, 200, "{r}");
            ids.push(r["id"].as_u64().unwrap());
        }
        let body = json!({"text": "una más"});
        let (code, r) = memory_call(addr, &phone, "POST", NOTES, Some(body.clone())).await;
        assert_eq!(
            (code, r["error"].as_str()),
            (409, Some("there are 50 notes: forget one"))
        );
        let (code, _) =
            memory_call(addr, &phone, "DELETE", &format!("{NOTES}/{}", ids[6]), None).await;
        assert_eq!(code, 204);
        let (code, r) = memory_call(addr, &phone, "POST", NOTES, Some(body)).await;
        assert_eq!(code, 200, "{r}");
        // Un id nuevo: ni el de una que hay ni el de la borrada.
        assert!(!ids.contains(&r["id"].as_u64().unwrap()), "{r}");
    }

    /// Un fichero que no se puede leer: 500 con el error, también `GET` (y no se pisa).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_voice_memory_says_when_it_cannot_read_its_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, phone) = memory_server(tmp.path()).await;
        let file = st.paths.state.join("voice-memory.json");
        std::fs::create_dir_all(&file).unwrap();
        let (code, r) = memory_call(
            addr,
            &phone,
            "POST",
            "/api/v1/voice/memory/notes",
            Some(json!({"text": "hola"})),
        )
        .await;
        assert_eq!(code, 500);
        assert!(
            r["error"]
                .as_str()
                .unwrap()
                .starts_with("could not read the memory: "),
            "{r}"
        );
        assert!(file.is_dir());
        let (code, r) = memory_call(addr, &phone, "GET", "/api/v1/voice/memory", None).await;
        assert_eq!(code, 500);
        assert!(
            r["error"]
                .as_str()
                .unwrap()
                .starts_with("could not read the memory: "),
            "{r}"
        );
    }

    // ---------- La carpeta de «consultas» ----------

    /// La carpeta vacía de la sesión «consultas»: siempre la misma, debajo de `<state>`, creada
    /// solo para el usuario; lo que pida el cuerpo no cuenta. La segunda vez, igual, sin tocar
    /// lo que haya dentro.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_consultas_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, phone) = memory_server(tmp.path()).await;
        const CONSULTAS: &str = "/api/v1/voice/consultas";
        let dir = std::path::absolute(st.paths.state.join("consultas")).unwrap();
        assert!(!dir.exists());

        let (code, r) = memory_call(addr, &phone, "POST", CONSULTAS, None).await;
        assert_eq!((code, &r), (200, &json!({ "cwd": dir })));
        assert!(std::path::Path::new(r["cwd"].as_str().unwrap()).is_absolute());
        let meta = std::fs::symlink_metadata(&dir).unwrap();
        assert!(meta.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        }
        // Vacía: nido no deja nada dentro.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        // Idempotente, y lo que haya dentro se queda.
        std::fs::write(dir.join("algo.txt"), "de Claude").unwrap();
        let (code, again) = memory_call(addr, &phone, "POST", CONSULTAS, None).await;
        assert_eq!((code, &again), (200, &r));
        assert_eq!(
            std::fs::read_to_string(dir.join("algo.txt")).unwrap(),
            "de Claude"
        );

        // La ruta no la elige quien pide.
        let elsewhere = tmp.path().join("otra");
        let body = json!({ "cwd": elsewhere, "path": elsewhere });
        let (code, other) = memory_call(addr, &phone, "POST", CONSULTAS, Some(body)).await;
        assert_eq!((code, &other), (200, &r));
        assert!(!elsewhere.exists());
    }

    /// Con el token de este equipo, 403 como la memoria, y no se crea nada.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_paired_device_gets_the_consultas_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, _) = memory_server(tmp.path()).await;
        let (code, r) = memory_call(addr, "local", "POST", "/api/v1/voice/consultas", None).await;
        assert_eq!(
            (code, r["error"].as_str()),
            (
                403,
                Some("only a paired phone or browser can use the voice memory")
            )
        );
        assert!(!st.paths.state.join("consultas").exists());
    }

    /// Lo que haya en esa ruta y no sea una carpeta (un fichero, un enlace, aunque lleve a una
    /// carpeta): 500, y se queda como estaba.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_consultas_folder_does_not_replace_what_is_there() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, phone) = memory_server(tmp.path()).await;
        let path = st.paths.state.join("consultas");
        std::fs::create_dir_all(&st.paths.state).unwrap();
        std::fs::write(&path, "no es una carpeta").unwrap();
        let (code, r) = memory_call(addr, &phone, "POST", "/api/v1/voice/consultas", None).await;
        assert_eq!(code, 500, "{r}");
        assert!(
            r["error"]
                .as_str()
                .unwrap()
                .starts_with("could not prepare the consultas folder: "),
            "{r}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "no es una carpeta");
        // En español, si se pide.
        let (code, r) = memory_call_in(
            addr,
            &phone,
            "POST",
            "/api/v1/voice/consultas",
            None,
            Some("es"),
        )
        .await;
        assert_eq!(code, 500);
        assert!(
            r["error"]
                .as_str()
                .unwrap()
                .starts_with("no se pudo preparar la carpeta de consultas: "),
            "{r}"
        );

        #[cfg(unix)]
        {
            let home = tmp.path().join("casa");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&home, &path).unwrap();
            let (code, r) =
                memory_call(addr, &phone, "POST", "/api/v1/voice/consultas", None).await;
            assert_eq!(code, 500, "{r}");
            assert!(
                r["error"].as_str().unwrap().ends_with(" is not a folder"),
                "{r}"
            );
            assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
            assert_eq!(std::fs::read_link(&path).unwrap(), home);
        }
    }

    fn view(id: &str) -> SessionView {
        SessionView {
            id: id.into(),
            name: id.into(),
            cwd: PathBuf::from("/tmp"),
            argv: vec!["claude".into()],
            autostart: false,
            created: 0,
            stopped: 0,
            alive: true,
            claude: None,
            folder: None,
            unread: false,
            opened_by: None,
            alerts: vec![],
            privileged: false,
            items_rev: 0,
            secret: None,
            browser_secret: None,
            plan: None,
            pending: 0,
            provider: None,
        }
    }

    /// Un nido en `dir` con un equipo «Mac» en el grupo que contesta a `status` lo que diga la
    /// prueba, y cuántas veces se le preguntó. Las madres se vuelven a mirar cada 50 ms.
    type Answer = Arc<std::sync::Mutex<e2e::PeerResult>>;
    fn with_mac(dir: &std::path::Path) -> (Arc<AppState>, Answer, Arc<AtomicUsize>) {
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, Launcher::Detached, None, true).unwrap();
        st.group.add_member("mac-id", "bWFj", "Mac");
        st.mcp_parents.set_ttl(Duration::from_millis(50));
        let answer: Answer = Arc::new(std::sync::Mutex::new(Ok(json!({"state": "working"}))));
        let asked = Arc::new(AtomicUsize::new(0));
        let (a, n) = (answer.clone(), asked.clone());
        assert!(st.set_peer_link(Box::new(move |_, method, _| {
            let r = if method == "status" {
                n.fetch_add(1, Ordering::SeqCst);
                a.lock().unwrap().clone()
            } else {
                Err((502, "sin conexión o versión antigua".into()))
            };
            Box::pin(async move { r })
        })));
        (st, answer, asked)
    }

    // ---------- El modo y el modelo ----------

    /// Un nido en `dir`, con su API en un puerto propio y una sesión cuyo guardián es un Claude
    /// de mentira (`prompt::fake`). Devuelve también cómo parar ese guardián.
    #[cfg(unix)]
    async fn with_fake_claude(
        dir: &std::path::Path,
    ) -> (
        Arc<AppState>,
        std::net::SocketAddr,
        String,
        Arc<std::sync::Mutex<prompt::fake::Claude>>,
        tokio::task::JoinHandle<()>,
    ) {
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, Launcher::Detached, None, true).unwrap();
        let session = Session {
            id: new_id(),
            name: "c".into(),
            cwd: dir.to_owned(),
            argv: vec!["claude".into()],
            env: vec![],
            autostart: false,
            created: now(),
            claude: Some(ClaudeLink {
                session_id: "conv".into(),
                config_dir: Some(dir.join("claude")),
                account: None,
                inside_shell: false,
            }),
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
        let id = st.registry.lock().await.add(session).unwrap().id;
        let claude = Arc::new(std::sync::Mutex::new(prompt::fake::Claude::default()));
        let mut holder = crate::ipc::Listener::bind(&st.paths.socket(&id))
            .await
            .unwrap();
        let c = claude.clone();
        let guard = tokio::spawn(async move {
            while let Ok(stream) = holder.accept().await {
                tokio::spawn(prompt::fake::serve(stream, c.clone()));
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(st.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (st, addr, id, claude, guard)
    }

    #[cfg(unix)]
    async fn post(
        addr: std::net::SocketAddr,
        path: String,
        body: serde_json::Value,
    ) -> (u16, serde_json::Value) {
        tokio::task::spawn_blocking(move || {
            crate::client::Api { addr, token: None }
                .request_with("POST", &path, Some(&body), &[], None)
                .unwrap()
        })
        .await
        .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_mode_route() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, id, claude, guard) = with_fake_claude(tmp.path()).await;
        let url = format!("/api/v1/sessions/{id}/mode");
        // Lo que no es un modo: 400, sin tocar nada.
        for body in [json!({}), json!({"mode": "turbo"}), json!({"mode": 3})] {
            let (code, r) = post(addr, url.clone(), body).await;
            assert_eq!(code, 400, "{r}");
        }
        let (code, r) = post(addr, url.clone(), json!({"mode": "turbo"})).await;
        assert_eq!(
            (code, r["error"].as_str()),
            (400, Some("unknown mode: “turbo”"))
        );
        let (code, _) = post(
            addr,
            "/api/v1/sessions/nadie/mode".into(),
            json!({"mode": "plan"}),
        )
        .await;
        assert_eq!(code, 404);
        assert!(claude.lock().unwrap().keys.is_empty());
        // Al modo pedido.
        let (code, r) = post(addr, url.clone(), json!({"mode": "plan"})).await;
        assert_eq!(
            (code, r.clone()),
            (200, json!({"ok": true, "mode": "plan"})),
            "{r}"
        );
        assert_eq!(
            prompt::mode(&claude.lock().unwrap().screen()),
            Some(prompt::Mode::Plan)
        );
        // Inalcanzable, o con un menú en pantalla: 409.
        let (code, r) = post(addr, url.clone(), json!({"mode": "bypassPermissions"})).await;
        assert_eq!(code, 409, "{r}");
        claude.lock().unwrap().permission = true;
        let (code, r) = post(addr, url.clone(), json!({"mode": "auto"})).await;
        assert_eq!(code, 409, "{r}");
        // Parada: 409.
        guard.abort();
        let _ = guard.await;
        std::fs::remove_file(st.paths.socket(&id)).unwrap();
        let (code, r) = post(addr, url, json!({"mode": "auto"})).await;
        assert_eq!(
            (code, r["error"].as_str()),
            (409, Some("the session is not running"))
        );
    }

    /// La transcripción de la sesión de `with_fake_claude`, con estas líneas.
    #[cfg(unix)]
    fn fake_transcript(dir: &std::path::Path, lines: &[serde_json::Value]) {
        let project = dir.join("claude/projects/-proyecto");
        std::fs::create_dir_all(&project).unwrap();
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(project.join("conv.jsonl"), text).unwrap();
    }

    #[cfg(unix)]
    fn enqueue(content: &str) -> serde_json::Value {
        json!({
            "type": "queue-operation",
            "operation": "enqueue",
            "timestamp": "2026-11-13T06:33:48.508Z",
            "sessionId": "conv",
            "content": content,
        })
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_queue_routes() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, id, claude, guard) = with_fake_claude(tmp.path()).await;
        fake_transcript(
            tmp.path(),
            &[
                enqueue("primero"),
                enqueue("<task-notification>\n<task-id>b1</task-id>\n</task-notification>"),
                enqueue("segundo\ncon dos líneas"),
            ],
        );
        for what in ["send", "edit"] {
            let url = format!("/api/v1/sessions/{id}/queue/{what}");
            // Sesión que no existe: 404.
            let (code, _) = post(
                addr,
                format!("/api/v1/sessions/nadie/queue/{what}"),
                json!({}),
            )
            .await;
            assert_eq!(code, 404);
            // Sin cola: 409.
            let (code, r) = post(addr, url.clone(), json!({})).await;
            assert_eq!(
                (code, r["error"].as_str()),
                (409, Some("Claude has no queued messages"))
            );
            // Con un permiso en pantalla: 409.
            {
                let mut c = claude.lock().unwrap();
                c.working = true;
                c.queue = vec!["primero".into(), "segundo\ncon dos líneas".into()];
                c.permission = true;
            }
            let (code, r) = post(addr, url.clone(), json!({})).await;
            assert_eq!(code, 409, "{r}");
            assert!(claude.lock().unwrap().keys.is_empty());
            let mut c = claude.lock().unwrap();
            c.permission = false;
            c.queue.clear();
        }
        // Con un borrador en la caja, editar: 409 sin tocar nada.
        {
            let mut c = claude.lock().unwrap();
            c.queue = vec!["primero".into(), "segundo\ncon dos líneas".into()];
            c.input = "a medio".into();
        }
        let (code, r) = post(addr, format!("/api/v1/sessions/{id}/queue/edit"), json!({})).await;
        assert_eq!(code, 409, "{r}");
        assert!(claude.lock().unwrap().keys.is_empty());
        claude.lock().unwrap().input.clear();
        // Editar: el texto, como lo apuntó la transcripción; la caja y la cola, vacías.
        let (code, r) = post(addr, format!("/api/v1/sessions/{id}/queue/edit"), json!({})).await;
        assert_eq!(
            (code, r.clone()),
            (
                200,
                json!({"ok": true, "text": "primero\nsegundo\ncon dos líneas"})
            ),
            "{r}"
        );
        {
            let mut c = claude.lock().unwrap();
            assert!(c.queue.is_empty() && c.input.is_empty() && c.sent_now.is_empty());
            // Otra vez en cola, para mandarla ya.
            c.queue = vec!["tercero".into()];
            c.keys.clear();
        }
        let (code, r) = post(addr, format!("/api/v1/sessions/{id}/queue/send"), json!({})).await;
        assert_eq!((code, r.clone()), (200, json!({"ok": true})), "{r}");
        {
            let c = claude.lock().unwrap();
            assert_eq!(c.keys, [b"\x18".to_vec(), b"\x13".to_vec()]);
            assert_eq!(c.sent_now, ["tercero"]);
        }
        // Que no se va: 409.
        {
            let mut c = claude.lock().unwrap();
            c.queue = vec!["cuarto".into()];
            c.send_now_ignored = true;
        }
        let (code, r) = post(addr, format!("/api/v1/sessions/{id}/queue/send"), json!({})).await;
        assert_eq!(code, 409, "{r}");
        // Parada: 409.
        guard.abort();
        let _ = guard.await;
        std::fs::remove_file(st.paths.socket(&id)).unwrap();
        let (code, r) = post(addr, format!("/api/v1/sessions/{id}/queue/send"), json!({})).await;
        assert_eq!(
            (code, r["error"].as_str()),
            (409, Some("the session is not running"))
        );
    }

    /// El siguiente `screen` de un `/live`.
    #[cfg(unix)]
    async fn next_screen(
        live: &mut (
                 impl futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin
             ),
    ) -> serde_json::Value {
        use futures_util::StreamExt;
        loop {
            let msg = live.next().await.unwrap().unwrap();
            if let tokio_tungstenite::tungstenite::Message::Text(t) = msg {
                let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
                if v["type"] == "screen" {
                    return v;
                }
            }
        }
    }

    /// Los `screen` de `/live` llevan la cola: la de la transcripción, solo si Claude la enseña.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_live_screen_has_the_queue() {
        use std::io::Write;
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (_st, addr, id, claude, _guard) = with_fake_claude(tmp.path()).await;
        let url = format!("ws://{addr}/api/v1/sessions/{id}/live");
        // En la transcripción hay uno que Claude no enseña (p. ej. tras un Esc): nada.
        fake_transcript(tmp.path(), &[enqueue("primero")]);
        let (mut live, _) = tokio_tungstenite::connect_async(url.clone()).await.unwrap();
        let v = next_screen(&mut live).await;
        assert_eq!(v["queued"], json!([]), "{v}");
        drop(live);
        // Claude enseña dos, pero la transcripción solo ha apuntado el primero.
        {
            let mut c = claude.lock().unwrap();
            c.working = true;
            c.queue = vec!["primero".into(), "segundo".into()];
        }
        let (mut live, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let v = next_screen(&mut live).await;
        assert_eq!(v["queued"], json!(["primero"]), "{v}");
        assert!(
            v["text"]
                .as_str()
                .unwrap()
                .contains("ctrl+x ctrl+s to send now")
        );
        // Apunta el segundo (y un aviso del sistema, que no se enseña): llega otra vez la
        // pantalla, con los dos, aunque no haya cambiado.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(tmp.path().join("claude/projects/-proyecto/conv.jsonl"))
            .unwrap();
        for l in [
            enqueue("<task-notification>\n</task-notification>"),
            enqueue("segundo"),
        ] {
            writeln!(f, "{l}").unwrap();
        }
        let v = tokio::time::timeout(Duration::from_secs(20), next_screen(&mut live))
            .await
            .expect("no llegó otra vez la pantalla");
        assert_eq!(v["queued"], json!(["primero", "segundo"]), "{v}");
    }

    /// En una pregunta con vista previa, cada opción lleva la suya (de la transcripción), no solo
    /// la del cursor (que es la que se ve).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_live_question_has_the_previews() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (_st, addr, id, claude, _guard) = with_fake_claude(tmp.path()).await;
        claude.lock().unwrap().raw =
            Some(include_str!("../tests/pantallas/pregunta_vista_previa.txt").to_owned());
        let option = |label: &str, preview: &str| json!({"label": label, "description": "", "preview": preview});
        fake_transcript(
            tmp.path(),
            &[
                json!({"type": "assistant", "uuid": "a1", "message": {"content": [
                {"type": "tool_use", "id": "t-1", "name": "AskUserQuestion", "input": {"questions": [{
                    "question": "¿Cómo lo dejo?", "header": "«estimado»", "multiSelect": false,
                    "options": [
                        option("Tilde en la píldora (Recommended)", "Bandeja: [ ~10 días ]"),
                        option("«estimado» en la píldora", "Bandeja: [ estimado ]"),
                        option("Solo en el detalle", "Detalle: estimado"),
                        option("Dejarlo como está", "Bandeja: [ 10 días ]"),
                    ]}]}}]}}),
            ],
        );
        let end = std::fs::metadata(tmp.path().join("claude/projects/-proyecto/conv.jsonl"))
            .unwrap()
            .len();
        // Desde el principio, y siguiendo desde el final (la app que vuelve con lo que ya tenía).
        for q in [String::new(), format!("?sid=conv&offset={end}")] {
            let url = format!("ws://{addr}/api/v1/sessions/{id}/live{q}");
            let (mut live, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            // La primera pantalla puede llegar antes de leer la transcripción: hasta que las traiga.
            let previews = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let v = next_screen(&mut live).await;
                    let p: Vec<_> = v["menu"]["options"]
                        .as_array()
                        .map(|o| o.iter().map(|o| o["preview"].clone()).collect())
                        .unwrap_or_default();
                    if p.len() == 4 && p[1].is_string() {
                        return p;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("no llegaron las vistas previas ({q})"));
            assert_eq!(
                previews,
                [
                    json!("Bandeja: [ ~10 días ]"),
                    json!("Bandeja: [ estimado ]"),
                    json!("Detalle: estimado"),
                    json!("Bandeja: [ 10 días ]")
                ]
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_model_route() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, id, claude, _guard) = with_fake_claude(tmp.path()).await;
        let url = format!("/api/v1/sessions/{id}/model");
        // Antes de ver el menú, los de siempre.
        assert_eq!(st.models(), DEFAULT_MODELS);
        for body in [json!({}), json!({"model": "  "}), json!({"model": 1})] {
            let (code, r) = post(addr, url.clone(), body).await;
            assert_eq!(code, 400, "{r}");
        }
        // Con un borrador en la caja: 409, sin tocar nada.
        claude.lock().unwrap().input = "a medio".into();
        let (code, r) = post(addr, url.clone(), json!({"model": "Opus"})).await;
        assert_eq!(code, 409, "{r}");
        assert!(claude.lock().unwrap().keys.is_empty());
        claude.lock().unwrap().input.clear();
        // Claude trabajando (según su estado): 409.
        st.views.send_replace(Listing {
            sessions: vec![SessionView {
                claude: Some(ClaudeView {
                    background: None,
                    session_id: "conv".into(),
                    running: true,
                    status: Some("busy".into()),
                    title: None,
                    account: None,
                    model: None,
                    models: vec![],
                    trusting: false,
                }),
                ..view(&id)
            }],
            folders: vec![],
        });
        let (code, r) = post(addr, url.clone(), json!({"model": "Opus"})).await;
        assert_eq!(code, 409, "{r}");
        assert!(claude.lock().unwrap().keys.is_empty());
        st.views.send_replace(Listing::default());
        // Bien: solo para esta sesión, y nido apunta los modelos del menú.
        let (code, r) = post(addr, url.clone(), json!({"model": "Opus"})).await;
        assert_eq!(
            (code, r.clone()),
            (200, json!({"ok": true, "model": "Opus 5.5"})),
            "{r}"
        );
        {
            let c = claude.lock().unwrap();
            assert_eq!(c.current, 1);
            assert!(!c.saved_default && !c.effort_changed);
        }
        let menu = [
            "Opus 5.5",
            "Fable 5.1",
            "Fable 5.2",
            "Sonnet 5.5",
            "Haiku 5.5",
        ];
        assert_eq!(st.models(), menu);
        assert_eq!(load_models(&st.paths.state.join("models.json")), menu);
        let info = tokio::task::spawn_blocking(move || {
            crate::client::Api { addr, token: None }
                .request("GET", "/api/v1/info", None)
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(info.1["models"], json!(menu));
        let link = st
            .registry
            .lock()
            .await
            .get(&id)
            .unwrap()
            .claude
            .clone()
            .unwrap();
        assert_eq!(st.model_of(&id, &link, true).as_deref(), Some("Opus 5.5"));
        // Una opción que no está: 409 (y el menú, cerrado).
        let (code, r) = post(addr, url.clone(), json!({"model": "Gemini"})).await;
        assert_eq!(code, 409, "{r}");
        assert_eq!(claude.lock().unwrap().menu, None);
    }

    /// Una petición tal cual (el cuerpo sin pasar por JSON), sin esperar la respuesta: el socket.
    #[cfg(unix)]
    fn raw_request(addr: std::net::SocketAddr, path: &str, body: &str) -> std::net::TcpStream {
        use std::io::Write;
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        write!(
            s,
            "POST {path} HTTP/1.0\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        s
    }

    /// La respuesta entera de `raw_request`: código y cuerpo.
    #[cfg(unix)]
    async fn raw(addr: std::net::SocketAddr, path: String, body: &'static str) -> (u16, String) {
        tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut s = raw_request(addr, &path, body);
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            let code = out.split_whitespace().nth(1).unwrap().parse().unwrap();
            let body = out.split_once("\r\n\r\n").unwrap().1.to_owned();
            (code, body)
        })
        .await
        .unwrap()
    }

    /// Un cuerpo que no es JSON: 400 con `{"error"}`, como el resto de la API.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn mode_and_model_with_a_body_that_is_not_json() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (_st, addr, id, claude, _guard) = with_fake_claude(tmp.path()).await;
        for what in ["mode", "model"] {
            for body in ["esto no", "{\"mode\": ", ""] {
                let (code, r) = raw(addr, format!("/api/v1/sessions/{id}/{what}"), body).await;
                assert_eq!(code, 400, "{what} {body:?}: {r}");
                let r: serde_json::Value = serde_json::from_str(&r).unwrap_or_default();
                assert!(r["error"].is_string(), "{what} {body:?}: {r}");
            }
        }
        assert!(claude.lock().unwrap().keys.is_empty());
    }

    /// (2) Si se corta la petición a mitad de `/model`, la secuencia sigue hasta el final (no
    /// queda `/model` en la caja ni el menú abierto).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cut_request_does_not_leave_model_half_done() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, id, claude, _guard) = with_fake_claude(tmp.path()).await;
        let url = format!("/api/v1/sessions/{id}/model");
        let sock =
            tokio::task::spawn_blocking(move || raw_request(addr, &url, r#"{"model": "Opus"}"#))
                .await
                .unwrap();
        // En cuanto ha escrito `/model`, se va.
        for _ in 0..200 {
            if !claude.lock().unwrap().keys.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        sock.shutdown(std::net::Shutdown::Both).unwrap();
        drop(sock);
        tokio::time::sleep(Duration::from_secs(5)).await;
        {
            let c = claude.lock().unwrap();
            assert_eq!(
                (c.current, c.menu, c.input.as_str()),
                (1, None, ""),
                "{:?}",
                c.keys
            );
            assert!(!c.saved_default);
        }
        // Y lo apuntó: el modelo elegido y los del menú.
        assert_eq!(st.models().len(), 5);
        let link = st
            .registry
            .lock()
            .await
            .get(&id)
            .unwrap()
            .claude
            .clone()
            .unwrap();
        assert_eq!(st.model_of(&id, &link, true).as_deref(), Some("Opus 5.5"));
    }

    #[tokio::test]
    async fn the_model_of_a_session() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, _, _) = with_mac(tmp.path());
        st.set_model_missing_ttl(Duration::ZERO);
        let config = tmp.path().join("claude");
        let dir = config.join("projects").join("-w");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("conv.jsonl");
        let reply = |model: &str| {
            format!(
                "{}\n",
                json!({"type": "assistant", "message": {"model": model, "content": []}})
            )
        };
        let link = ClaudeLink {
            session_id: "conv".into(),
            config_dir: Some(config),
            account: None,
            inside_shell: false,
        };
        let refresh = || st.refresh_models(vec![("s".into(), link.clone())]);
        // Sin transcripción aún: no se sabe.
        refresh().await;
        assert_eq!(st.model_of("s", &link, true), None);
        std::fs::write(&file, reply("claude-fable-5-2")).unwrap();
        refresh().await;
        assert_eq!(st.model_of("s", &link, true).as_deref(), Some("Fable 5.2"));
        // Puesto por nido: ese, hasta que Claude conteste.
        let at = std::fs::metadata(&file).unwrap().len();
        let chosen = |model: &str| ModelChosen {
            session_id: "conv".into(),
            model: model.into(),
            at,
        };
        st.model_chosen
            .lock()
            .unwrap()
            .insert("s".into(), chosen("Haiku 5.5"));
        assert_eq!(st.model_of("s", &link, true).as_deref(), Some("Haiku 5.5"));
        let mut text = std::fs::read_to_string(&file).unwrap();
        text += &reply("claude-haiku-5-5");
        std::fs::write(&file, &text).unwrap();
        refresh().await;
        assert_eq!(st.model_of("s", &link, true).as_deref(), Some("Haiku 5.5"));
        assert!(st.model_chosen.lock().unwrap().is_empty());
        // Si se para, lo puesto por nido ya no vale (era solo para esa vez).
        st.model_chosen.lock().unwrap().insert(
            "s".into(),
            ModelChosen {
                at: u64::MAX,
                ..chosen("Opus 5.5")
            },
        );
        assert_eq!(st.model_of("s", &link, false).as_deref(), Some("Haiku 5.5"));
    }

    /// (11) De la transcripción se lee solo lo nuevo (las líneas enteras), y si no está no se
    /// vuelve a buscar en cada escaneo.
    #[tokio::test]
    async fn the_model_is_read_from_what_is_new() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, _, _) = with_mac(tmp.path());
        let config = tmp.path().join("claude");
        let dir = config.join("projects").join("-w");
        let file = dir.join("conv.jsonl");
        let reply = |model: &str| {
            format!(
                "{}\n",
                json!({"type": "assistant", "message": {"model": model, "content": []}})
            )
        };
        let link = ClaudeLink {
            session_id: "conv".into(),
            config_dir: Some(config),
            account: None,
            inside_shell: false,
        };
        let refresh = || st.refresh_models(vec![("s".into(), link.clone())]);
        // No está: no se vuelve a buscar hasta que pase el rato.
        refresh().await;
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, reply("claude-haiku-5-5")).unwrap();
        refresh().await;
        assert_eq!(st.model_of("s", &link, true), None);
        st.set_model_missing_ttl(Duration::ZERO);
        st.model_seen
            .lock()
            .unwrap()
            .get_mut("s")
            .unwrap()
            .missing_until = None;
        refresh().await;
        assert_eq!(st.model_of("s", &link, true).as_deref(), Some("Haiku 5.5"));
        // Lo de antes no se vuelve a leer: cambiado en su sitio (mismo tamaño), no cuenta…
        let old = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, old.replace("claude-haiku-5-5", "claude-fable-5-2")).unwrap();
        let user = format!(
            "{}\n",
            json!({"type": "user", "message": {"content": "hola"}})
        );
        std::fs::write(
            &file,
            old.replace("claude-haiku-5-5", "claude-fable-5-2") + &user,
        )
        .unwrap();
        refresh().await;
        assert_eq!(st.model_of("s", &link, true).as_deref(), Some("Haiku 5.5"));
        // …lo nuevo sí, y una línea a medias espera a estar entera.
        let line = reply("claude-opus-5-5");
        let (half, rest) = line.split_at(20);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        std::io::Write::write_all(&mut f, half.as_bytes()).unwrap();
        refresh().await;
        assert_eq!(st.model_of("s", &link, true).as_deref(), Some("Haiku 5.5"));
        std::io::Write::write_all(&mut f, rest.as_bytes()).unwrap();
        refresh().await;
        assert_eq!(st.model_of("s", &link, true).as_deref(), Some("Opus 5.5"));
        // Otra conversación: desde el principio.
        std::fs::write(dir.join("otra.jsonl"), reply("claude-sonnet-5-5")).unwrap();
        let other = ClaudeLink {
            session_id: "otra".into(),
            ..link.clone()
        };
        st.refresh_models(vec![("s".into(), other.clone())]).await;
        assert_eq!(
            st.model_of("s", &other, true).as_deref(),
            Some("Sonnet 5.5")
        );
        assert_eq!(st.model_of("s", &link, true), None);
    }

    /// (12) El turno de teclear es de cada sesión: una secuencia larga en una no espera a las
    /// demás.
    #[tokio::test]
    async fn each_session_has_its_own_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, _, _) = with_mac(tmp.path());
        let a = st.turn("a").await;
        assert!(
            tokio::time::timeout(Duration::from_secs(1), st.turn("b"))
                .await
                .is_ok()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), st.turn("a"))
                .await
                .is_err()
        );
        drop(a);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), st.turn("a"))
                .await
                .is_ok()
        );
        // Los que no tiene nadie no se acumulan.
        let _c = st.turn("c").await;
        assert_eq!(st.turns.lock().unwrap().len(), 1);
    }

    /// Una hija abierta desde el Mac que pregunta (`Waiting`) o que terminó y no se ha visto.
    fn child(kind: AlertKind, opened_by: Option<&str>) -> SessionView {
        let mut v = view("hija");
        v.opened_by = opened_by.map(str::to_owned);
        v.unread = kind == AlertKind::Finished;
        let status = if kind == AlertKind::Waiting {
            "waiting"
        } else {
            "idle"
        };
        v.claude = Some(ClaudeView {
            background: None,
            session_id: "s".into(),
            running: true,
            status: Some(status.into()),
            title: None,
            account: None,
            model: None,
            models: vec![],
            trusting: false,
        });
        v
    }

    fn show(st: &AppState, v: SessionView) {
        st.views.send_replace(Listing {
            sessions: vec![v],
            folders: vec![],
        });
    }

    fn spawn_push(
        st: &Arc<AppState>,
        kind: AlertKind,
    ) -> tokio::task::JoinHandle<Option<(String, String, usize)>> {
        let st = st.clone();
        let a = Alert {
            session: "hija".into(),
            kind,
        };
        tokio::spawn(async move { st.alert_push(&a).await })
    }

    #[tokio::test]
    async fn a_child_alerts_once_its_parent_is_gone() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        for (kind, body) in [
            (AlertKind::Waiting, "Te necesita"),
            (AlertKind::Finished, "Terminó"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (st, answer, asked) = with_mac(dir.path());
            show(&st, child(kind, Some("mac-id/madre")));
            let task = spawn_push(&st, kind);
            // La madre vive: no se avisa, y se vuelve a mirar (sin lo recordado) cada poco.
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert!(
                !task.is_finished(),
                "{kind:?}: se calla mientras viva la madre"
            );
            assert!(asked.load(Ordering::SeqCst) >= 3, "{kind:?}");
            // Ya no vive: sale el aviso.
            *answer.lock().unwrap() = Ok(json!({"state": "stopped"}));
            let got = tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("a tiempo")
                .unwrap();
            let (title, text, _) = got.unwrap_or_else(|| panic!("{kind:?}: sin aviso"));
            assert_eq!((title.as_str(), text.as_str()), ("hija", body));
        }
    }

    #[tokio::test]
    async fn one_quiet_wait_per_session_and_kind() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (st, answer, asked) = with_mac(dir.path());
        show(&st, child(AlertKind::Finished, Some("mac-id/madre")));
        // La hija termina dos veces mientras vive la madre: se espera una sola vez.
        let first = spawn_push(&st, AlertKind::Finished);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let second = spawn_push(&st, AlertKind::Finished);
        let got = tokio::time::timeout(Duration::from_secs(5), second).await;
        assert_eq!(got.expect("enseguida").unwrap(), None);
        // Mientras, una pregunta cada rato (50 ms), no dos.
        let start = std::time::Instant::now();
        let before = asked.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let n = asked.load(Ordering::SeqCst) - before;
        let most = (start.elapsed().as_millis() / 50) as usize + 1;
        assert!(
            n >= 1 && n <= most,
            "{n} preguntas en {:?}",
            start.elapsed()
        );
        // Muere la madre: un solo aviso.
        *answer.lock().unwrap() = Ok(json!({"state": "stopped"}));
        let got = tokio::time::timeout(Duration::from_secs(5), first).await;
        assert!(got.expect("a tiempo").unwrap().is_some());
        // Ya no espera nadie: el siguiente sale (y no se queda la marca de la espera).
        st.finished_pushed.lock().unwrap().clear();
        let got =
            tokio::time::timeout(Duration::from_secs(5), spawn_push(&st, AlertKind::Finished))
                .await
                .expect("a tiempo")
                .unwrap();
        assert!(got.is_some());
        // Tampoco si se cancela la espera a medias.
        *answer.lock().unwrap() = Ok(json!({"state": "working"}));
        let cut = spawn_push(&st, AlertKind::Finished);
        tokio::time::sleep(Duration::from_millis(100)).await;
        cut.abort();
        let _ = cut.await;
        *answer.lock().unwrap() = Ok(json!({"state": "stopped"}));
        st.finished_pushed.lock().unwrap().clear();
        let got =
            tokio::time::timeout(Duration::from_secs(5), spawn_push(&st, AlertKind::Finished))
                .await
                .expect("a tiempo")
                .unwrap();
        assert!(got.is_some());
    }

    #[tokio::test]
    async fn a_quiet_alert_is_dropped_once_it_is_no_longer_needed() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (st, _, _) = with_mac(dir.path());
        show(&st, child(AlertKind::Waiting, Some("mac-id/madre")));
        let task = spawn_push(&st, AlertKind::Waiting);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!task.is_finished());
        // Ya no pregunta (le contestó la madre): no hay nada que avisar.
        let mut busy = child(AlertKind::Waiting, Some("mac-id/madre"));
        busy.claude.as_mut().unwrap().status = Some("busy".into());
        show(&st, busy);
        let got = tokio::time::timeout(Duration::from_secs(5), task).await;
        assert_eq!(got.expect("a tiempo").unwrap(), None);
    }

    #[tokio::test]
    async fn alerts_without_a_live_parent_go_out_at_once() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        for kind in [AlertKind::Waiting, AlertKind::Finished] {
            // Del usuario: sin preguntar a nadie.
            let dir = tempfile::tempdir().unwrap();
            let (st, answer, asked) = with_mac(dir.path());
            show(&st, child(kind, None));
            let got = spawn_push(&st, kind).await.unwrap();
            assert!(got.is_some(), "{kind:?}");
            assert_eq!(asked.load(Ordering::SeqCst), 0);
            // Madre parada, que no contesta o de un equipo que ya no es del grupo.
            for (by, r) in [
                ("mac-id/madre", Ok(json!({"state": "stopped"}))),
                (
                    "mac-id/otra",
                    Err((502, "sin conexión o versión antigua".into())),
                ),
                ("mac-id/tercera", Err((404, "no existe esa sesión".into()))),
                ("viejo-id/madre", Ok(json!({"state": "working"}))),
            ] {
                *answer.lock().unwrap() = r;
                st.finished_pushed.lock().unwrap().clear();
                show(&st, child(kind, Some(by)));
                let got = tokio::time::timeout(Duration::from_secs(5), spawn_push(&st, kind))
                    .await
                    .expect("a tiempo")
                    .unwrap();
                assert!(got.is_some(), "{kind:?} {by}");
            }
        }
    }

    #[test]
    fn a_sessions_own_alerts_are_never_quiet() {
        assert!(AppState::quiet_while_parent(AlertKind::Waiting));
        assert!(AppState::quiet_while_parent(AlertKind::Finished));
        assert!(!AppState::quiet_while_parent(AlertKind::Requested));
    }

    /// Al borrar una sesión se van su pregunta, sus secretos sin recordar y sus envíos; los
    /// recordados del equipo se quedan.
    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_session_drops_its_secrets_items_ask_and_plan() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (st, _, _) = with_mac(tmp.path());
        let session = Session {
            id: new_id(),
            name: "api".into(),
            cwd: tmp.path().to_owned(),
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
        let id = st.registry.lock().await.add(session).unwrap().id;
        let own = st.secrets.save_session(&id, "tok", b"v").unwrap();
        let team = st
            .secrets
            .save_team("gh", b"v", crate::secrets::Remember::Always, "api", 1)
            .unwrap();
        st.outbox.add_text(&id, "hola", None, 1).unwrap();
        let (mut waiter, _) = st.asks.join("npm", "x", &id, 1).unwrap();
        let plan: crate::plan::SetArgs =
            serde_json::from_value(json!({"phases": [{"id": "f1", "name": "Uno"}]})).unwrap();
        st.plans.set(&id, plan, 1).unwrap();
        let plan_file = st.paths.session_state(&id).join("plan.json");
        assert!(plan_file.exists());
        delete_session(&st, &id).await.unwrap();
        assert_eq!(waiter.wait().await.0, crate::secrets::Outcome::Closed);
        assert!(!own.exists() && !own.parent().unwrap().exists());
        assert!(team.exists());
        assert!(st.outbox.list(&id).is_empty());
        assert!(!st.paths.state.join("outbox").join(&id).exists());
        // Su plan, fuera: del disco y de memoria.
        assert!(!plan_file.exists());
        assert!(st.plans.summary(&id).is_none());
        assert!(st.plans.get(&id).is_none());
        // Y un plan_set que llegue tarde no lo vuelve a crear.
        let late: crate::plan::SetArgs =
            serde_json::from_value(json!({"phases": [{"id": "f1", "name": "Uno"}]})).unwrap();
        assert_eq!(
            st.plans.set(&id, late, 2).unwrap_err(),
            "la sesión ya no existe"
        );
        assert!(!st.paths.session_state(&id).exists());
    }

    #[test]
    fn a_pending_secret_counts_for_the_badge() {
        let mut v = view("a1");
        assert_eq!(attention(&[v.clone()]), 0);
        v.secret = Some(crate::secrets::AskView {
            id: "q1".into(),
            name: "tok".into(),
            reason: "x".into(),
            since: 1,
            until: 2,
        });
        assert_eq!(attention(&[v]), 1);
    }

    #[test]
    fn the_session_view_carries_its_pending_secret() {
        let mut v = view("a1");
        let json = serde_json::to_value(&v).unwrap();
        assert!(
            json.get("secret").is_none(),
            "sin pregunta, sin la clave: {json}"
        );
        v.secret = Some(crate::secrets::AskView {
            id: "q1".into(),
            name: "tok".into(),
            reason: "subir".into(),
            since: 1,
            until: 2,
        });
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(json["secret"]["name"], "tok");
        assert_eq!(json["secret"]["reason"], "subir");
        let keys: Vec<&String> = json["secret"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["id", "name", "reason", "since", "until"], "{json}");
        assert!(json["secret"].get("value").is_none());
    }

    #[test]
    fn attention_counts_unread_alerts() {
        let mut a = view("a");
        a.alerts.push(AlertRec {
            text: "listo".into(),
            at: 5,
            kind: None,
            item: None,
        });
        let b = view("b");
        assert!(still_alerting(&a, AlertKind::Requested));
        assert!(!still_alerting(&b, AlertKind::Requested));
        assert_eq!(attention(&[a, b]), 1);
    }

    #[test]
    fn only_alerts_after_seen_are_unread() {
        let alerts = vec![
            AlertRec {
                text: "vieja".into(),
                at: 10,
                kind: None,
                item: None,
            },
            AlertRec {
                text: "nueva".into(),
                at: 30,
                kind: None,
                item: None,
            },
        ];
        let unread = unread_alerts(&alerts, 20);
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].text, "nueva");
        assert!(unread_alerts(&alerts, 30).is_empty());
    }

    /// Un arranque que se mira en `keep_held` (ya visto su Claude) y se reinicia: el guardián
    /// nuevo aún sin Claude no es «su Claude se fue». Acaba sin tocar la bandeja.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn keep_held_leaves_a_restarted_session_alone() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        left_alone_after_restart(false).await;
    }

    /// Igual con el mismo pid (Windows los reutiliza enseguida): lo distingue cuándo arrancó.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn keep_held_tells_a_restart_with_the_same_pid() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        left_alone_after_restart(true).await;
    }

    /// Ver `keep_held_leaves_a_restarted_session_alone`; `same_pid`: el guardián nuevo tiene el
    /// pid del de antes (y su Claude sigue ahí).
    #[cfg(unix)]
    async fn left_alone_after_restart(same_pid: bool) {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let paths = Paths {
            runtime: d.join("run"),
            data: d.join("data"),
            state: d.join("state"),
            config: d.join("config"),
            home: d.to_owned(),
            server: None,
        };
        std::fs::create_dir_all(&paths.runtime).unwrap();
        let id = "s";
        // Su guardián atiende sin contestar (`look` tarda).
        let listener = tokio::net::UnixListener::bind(paths.socket(id)).unwrap();
        let mute = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((c, _)) = listener.accept().await {
                open.push(c);
            }
        });
        // El guardián de antes: esta prueba, con un «claude» debajo (bash por un enlace).
        std::os::unix::fs::symlink("/bin/bash", d.join("claude")).unwrap();
        let mut claude = std::process::Command::new(d.join("claude"))
            .args(["-c", "sleep 60 & wait"])
            .process_group(0)
            .spawn()
            .unwrap();
        std::fs::write(paths.pidfile(id), std::process::id().to_string()).unwrap();
        let inbox = crate::inbox::Inbox::load(d.join("inbox.json"));
        let task = tokio::spawn(keep_held(
            paths.clone(),
            None,
            None,
            inbox.hold(id),
            "s".into(),
            id.into(),
            None,
        ));
        // Que vea su Claude.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        // Reiniciada: otro guardián, aún sin Claude; o con el mismo pid, escrito después.
        let mut new = (!same_pid).then(|| {
            std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap()
        });
        let pid = new.as_ref().map_or(std::process::id(), |c| c.id());
        let pidfile = paths.pidfile(id);
        let before = std::fs::metadata(&pidfile).unwrap().modified().unwrap();
        std::fs::write(&pidfile, pid.to_string()).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&pidfile)
            .unwrap()
            .set_modified(before + Duration::from_secs(2))
            .unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(20), task).await;
        // Lo que se ve con el de antes tampoco vale (aún atiende, y su Claude sigue): es otro.
        let old = (std::process::id() as i32, Some(before));
        let seen_before = claude_with(&paths, id, old).await;
        let now = launch::holder_id(&paths, id).unwrap();
        let seen_now = claude_with(&paths, id, now).await;
        unsafe {
            libc::kill(-(claude.id() as i32), libc::SIGKILL);
        }
        let _ = claude.wait();
        if let Some(n) = new.as_mut() {
            let _ = n.kill();
            let _ = n.wait();
        }
        mute.abort();
        assert!(ended.is_ok(), "sigue mirando el arranque nuevo");
        assert_eq!(seen_before, Present::Replaced);
        let expected = if same_pid {
            Present::Claude
        } else {
            Present::NoClaude
        };
        assert_eq!(seen_now, expected);
        assert_eq!(inbox.refusal(id), None, "rechazó el arranque nuevo");
        assert!(!inbox.held(id));
    }

    #[test]
    fn keep_held_looks_less_often_after_a_minute() {
        assert_eq!(keep_pace(Duration::ZERO), Duration::from_secs(1));
        assert_eq!(keep_pace(Duration::from_secs(59)), Duration::from_secs(1));
        assert_eq!(keep_pace(Duration::from_secs(60)), Duration::from_secs(5));
        assert_eq!(keep_pace(Duration::from_secs(3600)), Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_long_silence_is_said_once() {
        let mut c = SlowCount::default();
        for _ in 1..SLOW_SAY {
            assert!(!c.slow());
        }
        assert!(c.slow(), "a la vez {SLOW_SAY}");
        // Una vez, aunque siga.
        for _ in 0..3 * SLOW_SAY {
            assert!(!c.slow());
        }
        // Seguidas: si contesta, se empieza a contar de nuevo (pero ya no se vuelve a decir).
        let mut c = SlowCount::default();
        for _ in 1..SLOW_SAY {
            assert!(!c.slow());
        }
        c.ok();
        for _ in 1..SLOW_SAY {
            assert!(!c.slow());
        }
        assert!(c.slow());
    }

    #[tokio::test]
    async fn the_check_before_releasing_waits_for_a_slow_holder() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let repl = include_str!("../tests/pantallas/normal.txt");
        let settled = || Some(tokio::time::Instant::now() - Duration::from_secs(5));
        // Su guardián sigue ahí pero no contesta a tiempo: retenida, y otra conexión.
        let (a, b) = tokio::io::duplex(1 << 16);
        let (rd, wr) = tokio::io::split(a);
        let mut s = prompt::Screen::new(rd, wr);
        assert_eq!(ready(&mut s, repl, &mut settled()).await, Ready::Reconnect);
        drop(b);
        // Cerrado de verdad: se suelta.
        let (a, b) = tokio::io::duplex(1 << 16);
        drop(b);
        let (rd, wr) = tokio::io::split(a);
        let mut s = prompt::Screen::new(rd, wr);
        assert_eq!(ready(&mut s, repl, &mut settled()).await, Ready::Release);
        // Sin la caja un rato, ni se pregunta.
        let (a, _b) = tokio::io::duplex(1 << 16);
        let (rd, wr) = tokio::io::split(a);
        let mut s = prompt::Screen::new(rd, wr);
        assert_eq!(ready(&mut s, repl, &mut None).await, Ready::Wait);
    }

    #[tokio::test]
    async fn restore_waits_for_the_registration_to_really_end() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let ms = Duration::from_millis;
        assert_eq!(
            registration_done(async {}, ms(50), ms(500)).await,
            Registered::InTime
        );
        // Pasa del aviso: se dice, y se sigue esperando a que acabe de verdad.
        let start = std::time::Instant::now();
        let slow = tokio::time::sleep(ms(200));
        assert_eq!(
            registration_done(slow, ms(50), ms(1000)).await,
            Registered::Late
        );
        assert!(start.elapsed() >= ms(200));
        // Hasta un tope.
        let start = std::time::Instant::now();
        let never = std::future::pending::<()>();
        assert_eq!(
            registration_done(never, ms(50), ms(300)).await,
            Registered::GaveUp
        );
        assert!(start.elapsed() >= ms(300) && start.elapsed() < ms(2000));
    }

    #[test]
    fn test_nidos_do_not_register_the_mcp() {
        assert!(registers_mcp(None, None));
        assert!(registers_mcp(None, Some("0".into())));
        // Con `NIDO_HOME` (pruebas, demos), no: tocaría el Claude de verdad del usuario.
        assert!(!registers_mcp(Some("/tmp/nido-a".into()), None));
        assert!(!registers_mcp(Some("/tmp/nido-a".into()), Some("0".into())));
        assert!(registers_mcp(Some("/tmp/nido-a".into()), Some("1".into())));
    }

    /// Una sesión de prueba (parada, sin Claude) en `cwd`.
    fn plain_session(name: &str, cwd: &std::path::Path) -> Session {
        Session {
            id: new_id(),
            name: name.into(),
            cwd: cwd.to_owned(),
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
        }
    }

    #[test]
    fn urgency_from_its_name() {
        assert_eq!(Urgency::parse(None), Ok(Urgency::Normal));
        assert_eq!(Urgency::parse(Some("low")), Ok(Urgency::Low));
        assert_eq!(Urgency::parse(Some("normal")), Ok(Urgency::Normal));
        assert_eq!(Urgency::parse(Some("urgent")), Ok(Urgency::Urgent));
        for bad in ["alta", "Urgent", "", " low"] {
            assert_eq!(
                Urgency::parse(Some(bad)),
                Err(format!(
                    "urgencia no válida: «{bad}» (low, normal o urgent)"
                ))
            );
        }
        // Del JSON: `null`, `""` o solo espacios, como si no viniera.
        for none in [json!(null), json!(""), json!("  ")] {
            assert_eq!(Urgency::of_json(Some(&none)), Ok(Urgency::Normal), "{none}");
        }
        assert_eq!(Urgency::of_json(None), Ok(Urgency::Normal));
        assert_eq!(Urgency::of_json(Some(&json!("low"))), Ok(Urgency::Low));
        assert!(Urgency::of_json(Some(&json!(3))).is_err());
        // De menos a más: lo que junta un push lleva la más alta.
        assert!(Urgency::Low < Urgency::Normal && Urgency::Normal < Urgency::Urgent);
        assert_eq!(Urgency::default(), Urgency::Normal);
        assert_eq!(serde_json::to_value(Urgency::Urgent).unwrap(), "urgent");
    }

    /// `POST /api/v1/sessions/{id}/alert` lleva la urgencia, opcional; una que no es de la lista
    /// es un 400 que dice cuáles valen (no el 422 del extractor).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_alert_route_takes_an_urgency() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, addr, _) = memory_server(tmp.path()).await;
        let id = st
            .registry
            .lock()
            .await
            .add(plain_session("api", tmp.path()))
            .unwrap()
            .id;
        let path = format!("/api/v1/sessions/{id}/alert");
        for bad in [json!("alta"), json!(3)] {
            let (code, e) = memory_call(
                addr,
                "local",
                "POST",
                &path,
                Some(json!({"text": "x", "urgency": bad})),
            )
            .await;
            assert_eq!(code, 400, "{bad}: {e}");
        }
        let (_, e) = memory_call(
            addr,
            "local",
            "POST",
            &path,
            Some(json!({"text": "x", "urgency": "alta"})),
        )
        .await;
        assert_eq!(
            e["error"],
            "invalid urgency: «alta» (low, normal or urgent)"
        );
        for body in [
            json!({"text": "una"}),
            json!({"text": "dos", "urgency": null}),
            json!({"text": "vacía", "urgency": ""}),
            json!({"text": "tres", "urgency": "low"}),
            json!({"text": "cuatro", "urgency": "normal"}),
            json!({"text": "cinco", "urgency": "urgent"}),
        ] {
            let (code, r) = memory_call(addr, "local", "POST", &path, Some(body.clone())).await;
            assert_eq!(code, 200, "{body}: {r}");
        }
        let alerts = st.registry.lock().await.get(&id).unwrap().alerts.clone();
        assert_eq!(alerts.len(), 6);
    }

    /// Lo que se junta para un push lleva la urgencia más alta de lo que junta; la primera, la
    /// suya (una baja sola sale baja).
    #[test]
    fn held_notes_keep_the_highest_urgency() {
        let mut t = AlertThrottle::default();
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let urgency = |t: &mut AlertThrottle| t.take("s").map(|h| h.urgency);
        assert_eq!(t.offer("s", None, "una", Urgency::Low, t0), Offer::Now);
        assert_eq!(urgency(&mut t), Some(Urgency::Low));
        t.offer("s", None, "dos", Urgency::Low, at(1));
        t.offer("s", None, "tres", Urgency::Low, at(2));
        assert_eq!(urgency(&mut t), Some(Urgency::Low));
        t.offer("s", None, "cuatro", Urgency::Low, at(3));
        t.offer("s", Some(NoteKind::File), "a.pdf", Urgency::Normal, at(4));
        t.offer("s", None, "cinco", Urgency::Low, at(5));
        assert_eq!(urgency(&mut t), Some(Urgency::Normal));
        t.offer("s", None, "seis", Urgency::Normal, at(6));
        assert_eq!(urgency(&mut t), Some(Urgency::Normal));
    }

    /// Una sesión de prueba con un teléfono que recibe avisos, conectada a un hub de mentira
    /// que los da por enviados.
    async fn pushing_state(
        dir: &std::path::Path,
    ) -> (Arc<AppState>, e2e::Phone, hub::fake::Recorder, String) {
        pushing_state_with(dir, hub::fake::pushing().await).await
    }

    /// Como [`pushing_state`], con el hub de mentira `rec`.
    async fn pushing_state_with(
        dir: &std::path::Path,
        rec: hub::fake::Recorder,
    ) -> (Arc<AppState>, e2e::Phone, hub::fake::Recorder, String) {
        let st = hub_state(dir);
        let phone = st
            .phones
            .lock()
            .unwrap()
            .add(&[1u8; 32], "tel", Some("tel-en-el-hub".into()))
            .unwrap();
        hub::fake::connect(&st.hub, st.clone(), rec.addr).await;
        let id = st
            .registry
            .lock()
            .await
            .add(plain_session("api", dir))
            .unwrap()
            .id;
        (st, phone, rec, id)
    }

    /// El siguiente aviso que llega al hub, ya abierto con la clave del teléfono.
    async fn next_push(rec: &mut hub::fake::Recorder, phone: &e2e::Phone) -> String {
        let p = rec.next("push").await;
        assert_eq!(p["device"], "tel-en-el-hub");
        hub::fake::unseal(&phone.push_key, p["e"].as_str().unwrap())
    }

    /// El aviso cifrado lleva `urgency` si no es normal (el hub no lo ve: va dentro).
    #[tokio::test]
    async fn the_sealed_push_carries_its_urgency() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, phone, mut rec, _) = pushing_state(tmp.path()).await;
        for (urgency, want) in [
            (
                Urgency::Low,
                r#"{"badge":2,"body":"listo","session":"s1","title":"🔔 api (mac)","urgency":"low"}"#,
            ),
            (
                Urgency::Normal,
                r#"{"badge":2,"body":"listo","session":"s1","title":"🔔 api (mac)"}"#,
            ),
            (
                Urgency::Urgent,
                r#"{"badge":2,"body":"listo","session":"s1","title":"🔔 api (mac)","urgency":"urgent"}"#,
            ),
        ] {
            let failed = st.push_all("🔔 api (mac)", "listo", "s1", 2, urgency).await;
            assert!(failed.is_empty(), "{failed:?}");
            assert_eq!(next_push(&mut rec, &phone).await, want, "{urgency:?}");
        }
    }

    /// Una urgente lleva su propia clave de colapso: el siguiente aviso de la sesión no la
    /// sustituye en el teléfono. Las demás, la de la sesión.
    #[tokio::test]
    async fn an_urgent_push_has_its_own_collapse_key() {
        assert_eq!(
            collapse_key("s1", Urgency::Low),
            collapse_key("s1", Urgency::Normal)
        );
        assert_ne!(
            collapse_key("s1", Urgency::Urgent),
            collapse_key("s1", Urgency::Normal)
        );
        assert_ne!(
            collapse_key("s1", Urgency::Normal),
            collapse_key("s2", Urgency::Normal)
        );
        // La que llega al hub.
        let tmp = tempfile::tempdir().unwrap();
        let (st, _, mut rec, _) = pushing_state(tmp.path()).await;
        let mut keys = Vec::new();
        for urgency in [Urgency::Normal, Urgency::Urgent] {
            st.push_all("t", "b", "s1", 0, urgency).await;
            keys.push(rec.next("push").await["collapse"].clone());
        }
        assert_eq!(keys[0], json!(collapse_key("s1", Urgency::Normal)));
        assert_eq!(keys[1], json!(collapse_key("s1", Urgency::Urgent)));
    }

    /// Una alerta baja sale baja; una normal, sin el campo.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_low_alert_goes_out_low() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, phone, mut rec, id) = pushing_state(tmp.path()).await;
        st.session_alert(&id, "copia hecha", Urgency::Low)
            .await
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&next_push(&mut rec, &phone).await).unwrap();
        assert_eq!(v["body"], "copia hecha");
        assert_eq!(v["session"], json!(id));
        assert_eq!(v["urgency"], "low");
    }

    /// Una urgente sale sin pasar por el freno (ni cuenta para él ni se junta), como mucho una
    /// por minuto y sesión.
    #[test]
    fn urgent_ones_skip_the_throttle_once_a_minute() {
        let mut t = AlertThrottle::default();
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        assert!(t.urgent("s", t0));
        assert_eq!(t.pending("s"), 0);
        // No cuenta para el freno: una normal justo después sale ya.
        assert_eq!(
            t.offer("s", None, "normal", Urgency::Normal, at(1)),
            Offer::Now
        );
        t.take("s");
        assert!(!t.urgent("s", at(30)));
        assert!(!t.urgent("s", at(59)));
        // Otra sesión, por su cuenta.
        assert!(t.urgent("otra", at(30)));
        assert!(t.urgent("s", at(60)));
        assert!(!t.urgent("s", at(61)));
        assert_eq!(t.pending("s"), 0);
    }

    /// Justo después del push 🔑 de un secreto (que cuenta para el freno), una urgente sale
    /// igual, al momento.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_urgent_alert_right_after_a_secret_push() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, phone, mut rec, id) = pushing_state(tmp.path()).await;
        let host = <AppState as e2e::Host>::host_name(&st);
        st.secret_push(&id, "token").await;
        let v: serde_json::Value =
            serde_json::from_str(&next_push(&mut rec, &phone).await).unwrap();
        assert_eq!(v["title"], format!("🔑 api ({host})"));
        assert_eq!(v.get("urgency"), None);
        st.session_alert(&id, "se cayó la base", Urgency::Urgent)
            .await
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&next_push(&mut rec, &phone).await).unwrap();
        assert_eq!(v["title"], format!("⚠️ 🔔 api ({host})"));
        assert_eq!(v["urgency"], "urgent");
    }

    /// Con una normal esperando al freno, una urgente sale al momento y la que esperaba sale
    /// igual, a su hora (sola: la urgente no se juntó con ella).
    #[tokio::test(flavor = "multi_thread")]
    async fn an_urgent_alert_leaves_the_waiting_ones_on_time() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, phone, mut rec, id) = pushing_state(tmp.path()).await;
        let host = <AppState as e2e::Host>::host_name(&st);
        let t0 = Instant::now();
        st.session_alert(&id, "una", Urgency::Normal).await.unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&next_push(&mut rec, &phone).await).unwrap();
        assert_eq!(v["body"], "una");
        // Esta espera al freno (30 s desde la de antes).
        st.session_alert(&id, "dos", Urgency::Normal).await.unwrap();
        assert_eq!(st.alert_throttle.lock().unwrap().pending(&id), 1);
        st.session_alert(&id, "se cayó la base", Urgency::Urgent)
            .await
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&next_push(&mut rec, &phone).await).unwrap();
        assert_eq!(v["body"], "se cayó la base");
        assert_eq!(v["urgency"], "urgent");
        assert!(t0.elapsed() < ALERT_EVERY);
        assert_eq!(st.alert_throttle.lock().unwrap().pending(&id), 1);
        // La que esperaba, a su hora, con lo suyo.
        let p = rec
            .next_in("push", ALERT_EVERY + Duration::from_secs(15))
            .await;
        assert!(
            t0.elapsed() >= ALERT_EVERY - Duration::from_secs(1),
            "{:?}",
            t0.elapsed()
        );
        let v: serde_json::Value = serde_json::from_str(&hub::fake::unseal(
            &phone.push_key,
            p["e"].as_str().unwrap(),
        ))
        .unwrap();
        assert_eq!(v["title"], format!("🔔 api ({host})"));
        assert_eq!(v["body"], "dos");
        assert_eq!(v.get("urgency"), None);
    }

    /// El minuto de la urgente se devuelve si su push no sale; uno viejo no quita uno nuevo.
    #[test]
    fn an_urgent_that_did_not_go_out_does_not_spend_the_minute() {
        let mut t = AlertThrottle::default();
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        assert!(t.urgent("s", t0));
        t.spare_urgent("s", t0);
        assert!(t.urgent("s", at(1)));
        // El de antes ya no es el suyo: no lo quita.
        t.spare_urgent("s", t0);
        assert!(!t.urgent("s", at(2)));
    }

    /// Si el hub no da por enviada una urgente, su minuto no cuenta: la siguiente sale urgente.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_urgent_push_that_fails_does_not_spend_the_minute() {
        use hub::fake::Reply;
        let tmp = tempfile::tempdir().unwrap();
        let first = std::sync::atomic::AtomicBool::new(true);
        let rec = hub::fake::recording(move |v| {
            let req = v.get("push")?["req"].clone();
            let fail = first.swap(false, std::sync::atomic::Ordering::SeqCst);
            Some(Reply::Send(if fail {
                json!({ "pushed": { "req": req, "ok": false, "error": "no salió" } })
            } else {
                json!({ "pushed": { "req": req, "ok": true } })
            }))
        })
        .await;
        let (st, phone, mut rec, id) = pushing_state_with(tmp.path(), rec).await;
        st.session_alert(&id, "uno", Urgency::Urgent).await.unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&next_push(&mut rec, &phone).await).unwrap();
        assert_eq!(v["urgency"], "urgent");
        // Hasta que se entera de que no salió.
        let spared = async {
            while st.alert_throttle.lock().unwrap().urgent.contains_key(&id) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), spared)
            .await
            .expect("el minuto de la urgente que no salió sigue gastado");
        st.session_alert(&id, "dos", Urgency::Urgent).await.unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&next_push(&mut rec, &phone).await).unwrap();
        assert_eq!(
            (&v["body"], &v["urgency"]),
            (&json!("dos"), &json!("urgent"))
        );
    }

    /// Una urgente sale al momento, con «⚠️ » delante del título, aunque acabe de salir otra
    /// de la sesión; la segunda del minuto va como normal.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_urgent_alert_rings_at_once_once_a_minute() {
        let tmp = tempfile::tempdir().unwrap();
        let (st, phone, mut rec, id) = pushing_state(tmp.path()).await;
        let host = <AppState as e2e::Host>::host_name(&st);
        let mut next = async || -> serde_json::Value {
            serde_json::from_str(&next_push(&mut rec, &phone).await).unwrap()
        };
        st.session_alert(&id, "ya", Urgency::Normal).await.unwrap();
        let v = next().await;
        assert_eq!((&v["body"], v.get("urgency")), (&json!("ya"), None));
        // Con el freno puesto por la de antes: la urgente sale igual, y sola.
        st.session_alert(&id, "se cayó la base", Urgency::Urgent)
            .await
            .unwrap();
        let v = next().await;
        assert_eq!(v["title"], format!("⚠️ 🔔 api ({host})"));
        assert_eq!(v["body"], "se cayó la base");
        assert_eq!(v["urgency"], "urgent");
        assert_eq!(st.alert_throttle.lock().unwrap().pending(&id), 0);

        // Otra sesión: dos urgentes seguidas. La segunda, como normal (y sale ya: la urgente
        // no contó para el freno).
        let otra = st
            .registry
            .lock()
            .await
            .add(plain_session("web", tmp.path()))
            .unwrap()
            .id;
        st.session_alert(&otra, "uno", Urgency::Urgent)
            .await
            .unwrap();
        let v = next().await;
        assert_eq!(v["title"], format!("⚠️ 🔔 web ({host})"));
        assert_eq!(v["urgency"], "urgent");
        st.session_alert(&otra, "dos", Urgency::Urgent)
            .await
            .unwrap();
        let v = next().await;
        assert_eq!(v["title"], format!("🔔 web ({host})"));
        assert_eq!(v["body"], "dos");
        assert_eq!(v.get("urgency"), None, "{v}");
    }

    #[test]
    fn throttle_one_push_every_30_s() {
        let mut t = AlertThrottle::default();
        let t0 = Instant::now();
        assert_eq!(t.remaining("s", t0), Duration::ZERO);
        assert!(t.allow("s", t0));
        assert!(!t.allow("s", t0 + Duration::from_secs(10)));
        assert_eq!(
            t.remaining("s", t0 + Duration::from_secs(10)),
            Duration::from_secs(20)
        );
        // Otra sesión no espera.
        assert!(t.allow("otra", t0 + Duration::from_secs(10)));
        assert!(!t.allow("s", t0 + Duration::from_secs(29)));
        assert!(t.allow("s", t0 + Duration::from_secs(30)));
        assert!(!t.allow("s", t0 + Duration::from_secs(31)));
    }

    #[test]
    fn throttle_offer_sequence() {
        let mut t = AlertThrottle::default();
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let took = |t: &mut AlertThrottle| t.take("s").map(|h| (h.count, h.text));
        assert_eq!(t.offer("s", None, "una", Urgency::Normal, t0), Offer::Now);
        assert_eq!(took(&mut t), Some((1, "una".to_owned())));
        assert_eq!(
            t.offer("s", None, "dos", Urgency::Normal, at(10)),
            Offer::Schedule(Duration::from_secs(20))
        );
        assert_eq!(
            t.offer("s", None, "tres", Urgency::Normal, at(12)),
            Offer::Joined
        );
        assert_eq!(t.pending("s"), 2);
        // Otra sesión, por su cuenta.
        assert_eq!(
            t.offer("otra", None, "x", Urgency::Normal, at(12)),
            Offer::Now
        );
        assert_eq!(took(&mut t), Some((2, "tres".to_owned())));
        assert_eq!(t.pending("s"), 0);
        assert_eq!(took(&mut t), None);
        assert_eq!(
            t.offer("s", None, "cuatro", Urgency::Normal, at(20)),
            Offer::Schedule(Duration::from_secs(10))
        );
        // Si sale ya, se lleva también las que esperaban.
        assert_eq!(
            t.offer("s", None, "cinco", Urgency::Normal, at(30)),
            Offer::Now
        );
        assert_eq!(took(&mut t), Some((2, "cinco".to_owned())));
    }

    #[test]
    fn mixed_kinds_are_not_only_alerts_and_a_secret_stamps_the_throttle() {
        let mut t = AlertThrottle::default();
        let t0 = Instant::now();
        t.stamp("s", t0);
        assert!(matches!(
            t.offer("s", Some(NoteKind::Clipboard), "orden", Urgency::Normal, t0),
            Offer::Schedule(_)
        ));
        t.offer("s", None, "listo", Urgency::Normal, t0);
        let h = t.take("s").unwrap();
        assert_eq!((h.count, h.only_alerts, h.kind), (2, false, None));
    }

    #[test]
    fn a_secret_push_while_others_wait_puts_them_off() {
        let mut t = AlertThrottle::default();
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        assert_eq!(t.offer("s", None, "una", Urgency::Normal, t0), Offer::Now);
        t.take("s");
        assert_eq!(
            t.offer("s", Some(NoteKind::File), "a.pdf", Urgency::Normal, at(10)),
            Offer::Schedule(Duration::from_secs(20))
        );
        // Sale el push de un secreto antes de que le toque: espera otros 30 s, no se pierde.
        t.stamp("s", at(25));
        assert_eq!(t.due("s", at(30)), Some(Duration::from_secs(25)));
        assert_eq!(t.pending("s"), 1);
        assert_eq!(t.due("s", at(55)), None);
        assert_eq!(t.take("s").map(|h| h.count), Some(1));
        // Sin ninguna esperando, nada (y no cuenta como push).
        assert_eq!(t.due("s", at(90)), None);
        assert_eq!(
            t.offer("s", None, "otra", Urgency::Normal, at(90)),
            Offer::Now
        );
    }

    #[test]
    fn push_text_by_kind_and_count() {
        let h = |count, kind, text: &str, only_alerts| Held {
            count,
            kind,
            text: text.into(),
            only_alerts,
            urgency: Urgency::Normal,
        };
        let p = |h: Held| push_text("api", "mac", &h);
        assert_eq!(
            p(h(1, None, "listo", true)),
            ("🔔 api (mac)".into(), "listo".into())
        );
        assert_eq!(
            p(h(3, None, "tres", true)),
            ("🔔 api (mac)".into(), "3 alertas: tres".into())
        );
        assert_eq!(
            p(h(1, Some(NoteKind::Clipboard), "la orden", false)),
            ("📋 api (mac)".into(), "la orden".into())
        );
        assert_eq!(
            p(h(1, Some(NoteKind::File), "informe.pdf", false)),
            ("📎 api (mac)".into(), "informe.pdf".into())
        );
        assert_eq!(
            p(h(3, Some(NoteKind::File), "x", false)),
            ("🔔 api (mac)".into(), "3 envíos de api".into())
        );
    }

    #[test]
    fn alert_text_is_trimmed_and_cut() {
        assert_eq!(alert_text("  hola \n"), Some("hola".to_owned()));
        assert_eq!(alert_text("   "), None);
        let long = "á".repeat(600);
        assert_eq!(alert_text(&long).unwrap().chars().count(), 500);
        // El corte puede dejar un espacio al final: fuera también.
        let cut = format!("{} {}", "a".repeat(499), "b".repeat(10));
        assert_eq!(alert_text(&cut), Some("a".repeat(499)));
    }

    #[test]
    fn alert_text_has_no_control_characters() {
        // Saltos de línea y tabuladores, sí.
        assert_eq!(alert_text("uno\n\tdos"), Some("uno\n\tdos".to_owned()));
        // Colores, títulos de ventana (OSC con BEL o con ST), cursor, borrar pantalla: fuera
        // enteros, sin dejar restos.
        assert_eq!(
            alert_text("\u{1b}[1;31mrojo\u{1b}[0m y \u{1b}]0;título\u{7}nada"),
            Some("rojo y nada".to_owned())
        );
        assert_eq!(
            alert_text("a\u{1b}]8;;https://x\u{1b}\\enlace\u{1b}]8;;\u{1b}\\b"),
            Some("aenlaceb".to_owned())
        );
        assert_eq!(
            alert_text("\u{1b}[2J\u{1b}[H\u{1b}7hola\u{1b}8"),
            Some("hola".to_owned())
        );
        // Otros C0, DEL y C1 (también el CSI de un byte).
        assert_eq!(
            alert_text("a\u{0}b\u{7}c\rd\u{7f}e\u{85}f\u{9b}31mg"),
            Some("abcdef31mg".to_owned())
        );
        // Solo control: vacía.
        assert_eq!(alert_text("\u{1b}[0m\u{7}"), None);
        // Un ESC suelto al final no rompe nada.
        assert_eq!(alert_text("fin\u{1b}"), Some("fin".to_owned()));
    }

    #[test]
    fn the_cli_waits_long_enough_for_a_session_to_stop() {
        // Parar una sesión con su trabajo en segundo plano (y reiniciarla) cabe con margen en lo
        // que espera `nido stop|restart|start|rm`.
        assert!(SESSION_OP_WORST * 2 <= crate::client::SESSION_OP_TIMEOUT);
        // Y lo mismo, pedido a otro equipo.
        for m in ["start", "stop", "close"] {
            assert!(peer_wait(m) >= SESSION_OP_WORST * 2, "{m}");
        }
        assert_eq!(peer_wait("read"), Duration::from_secs(15));
        assert!(
            SESSION_OP_WORST >= Duration::from_secs(40),
            "{SESSION_OP_WORST:?}"
        );
    }

    // ---------- Buscar y el chat alrededor de un mensaje ----------

    /// Un nido en `dir` con su API en un puerto propio y una sesión «trabajo» (carpeta «web»)
    /// con un Claude cuya transcripción es `transcript`.
    async fn with_transcript(
        dir: &std::path::Path,
        transcript: &str,
    ) -> (Arc<AppState>, std::net::SocketAddr, String) {
        let paths = Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, Launcher::Detached, None, true).unwrap();
        let project = dir.join("claude").join("projects").join("-w");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("conv.jsonl"), transcript).unwrap();
        let session = Session {
            id: new_id(),
            name: "trabajo".into(),
            cwd: dir.to_owned(),
            argv: vec!["claude".into()],
            env: vec![],
            autostart: false,
            created: now(),
            claude: Some(ClaudeLink {
                session_id: "conv".into(),
                config_dir: Some(dir.join("claude")),
                account: None,
                inside_shell: false,
            }),
            folder: Some("Web".into()),
            finished: 0,
            stopped: 0,
            seen: 0,
            opened_by: None,
            alerts: vec![],
            provider: None,
            privileged: false,
            browser: None,
        };
        let id = st.registry.lock().await.add(session).unwrap().id;
        st.scan().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(st.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (st, addr, id)
    }

    async fn get_json(addr: std::net::SocketAddr, path: &str) -> (u16, serde_json::Value) {
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            crate::client::Api { addr, token: None }
                .request_with("GET", &path, None, &[], None)
                .unwrap()
        })
        .await
        .unwrap()
    }

    /// `pending` de cada sesión en la lista: los mensajes de su bandeja aún sin entregar (falta si
    /// no hay). Dado a su `nido mcp` no basta; al verse en su transcripción baja, y la lista se
    /// entera ya (sin esperar al escaneo de cada 2 s).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_list_counts_the_pending_messages() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let line = said_line("user", "u1", "hola", "2026-11-12T10:00:00Z");
        let (st, addr, id) = with_transcript(tmp.path(), &format!("{line}\n")).await;
        let pending = |list: &serde_json::Value| list[0].get("pending").cloned();
        let (_, list) = get_json(addr, "/api/v1/sessions").await;
        assert_eq!(list[0]["alive"], false, "{list}");
        assert_eq!(pending(&list), None, "sin mensajes no está: {list}");
        let msg = |m: &str| crate::inbox::Msg {
            id: m.into(),
            from: "padre".into(),
            from_id: "k1/padre".into(),
            machine: "Mac".into(),
            text: format!("texto {m}"),
            at: 1,
            notice: None,
        };
        st.inbox.push(&id, msg("m1")).unwrap();
        st.inbox.push(&id, msg("m2")).unwrap();
        let (_, list) = get_json(addr, "/api/v1/sessions").await;
        assert_eq!(pending(&list), Some(json!(2)), "{list}");
        // Dado a su `nido mcp`: aún no se ha visto en su conversación.
        assert_eq!(st.inbox.ack(&id, &["m1".into()], true), 1);
        let (_, list) = get_json(addr, "/api/v1/sessions").await;
        assert_eq!(pending(&list), Some(json!(2)), "{list}");

        // Sin nada nuevo en la transcripción no se avisa; con m1 en ella, sí.
        let drain = || tokio::time::timeout(Duration::from_millis(50), st.refresh.notified());
        let _ = drain().await;
        crate::mcp_api::check_delivery(&st, &id, None).await;
        assert!(drain().await.is_err(), "nada entregado: sin aviso");
        let delivered = json!({
            "type": "user",
            "message": {"role": "user",
                "content": "<channel source=\"nido\" from=\"padre\" msg_id=\"m1\">\ntexto m1\n</channel>"},
            "origin": {"kind": "channel", "server": "nido"},
        });
        let conv = tmp.path().join("claude/projects/-w/conv.jsonl");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&conv)
            .unwrap();
        std::io::Write::write_all(&mut f, format!("{delivered}\n").as_bytes()).unwrap();
        drop(f);
        crate::mcp_api::check_delivery(&st, &id, None).await;
        tokio::time::timeout(Duration::from_secs(5), st.refresh.notified())
            .await
            .expect("entregado: la lista se entera");
        let (_, list) = get_json(addr, "/api/v1/sessions").await;
        assert_eq!(pending(&list), Some(json!(1)), "{list}");

        // Borrada la sesión, su bandeja también.
        delete_session(&st, &id).await.unwrap();
        assert_eq!(st.inbox.count(&id), 0);
    }

    /// `DELETE …/items/{item}`: fuera para todos (de la lista y su contenido) y sus notas; la
    /// lista de sesiones lo dice con `items_rev`. Ya quitado, o uno que no existe: 404.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_dismiss_item_route() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let line = said_line("user", "u1", "hola", "2026-11-12T10:00:00Z");
        let (st, addr, id) = with_transcript(tmp.path(), &line).await;
        let a = st.outbox.add_text(&id, "uno", None, 1).unwrap();
        let b = st.outbox.add_text(&id, "dos", None, 2).unwrap();
        st.registry
            .lock()
            .await
            .add_note(
                &id,
                "uno",
                now_ms(),
                Some(NoteKind::Clipboard),
                Some(a.id.clone()),
            )
            .unwrap();
        let rev = |l: &serde_json::Value| l[0]["items_rev"].as_u64().unwrap_or(0);
        let (_, list) = get_json(addr, "/api/v1/sessions").await;
        let before = rev(&list);
        assert!(before > 0, "{list}");
        assert_eq!(list[0]["alerts"][0]["item"], a.id.as_str());
        let delete = |path: String| async move {
            tokio::task::spawn_blocking(move || {
                crate::client::Api { addr, token: None }
                    .request_with("DELETE", &path, None, &[], None)
                    .unwrap()
            })
            .await
            .unwrap()
        };
        let url = format!("/api/v1/sessions/{id}/items/{}", a.id);
        assert_eq!(delete(url.clone()).await, (200, json!({"ok": true})));
        let (code, r) = get_json(addr, &format!("/api/v1/sessions/{id}/items")).await;
        assert_eq!(code, 200);
        let ids: Vec<&str> = r["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, [b.id.as_str()]);
        let (code, r) = get_json(addr, &url).await;
        assert_eq!((code, r["error"].as_str()), (404, Some("no such item")));
        // Los demás dispositivos lo saben por la lista de sesiones; y su nota ya no sale.
        let (_, list) = get_json(addr, "/api/v1/sessions").await;
        assert!(rev(&list) > before, "{list}");
        assert!(
            list[0].get("alerts").is_none_or(|a| a == &json!([])),
            "{list}"
        );
        // Otra vez, uno que no existe o de una sesión que no existe: 404.
        let (code, r) = delete(url.clone()).await;
        assert_eq!((code, r["error"].as_str()), (404, Some("no such item")));
        let (code, _) = delete(format!("/api/v1/sessions/{id}/items/0a1b2c3d")).await;
        assert_eq!(code, 404);
        let (code, _) = delete(format!("/api/v1/sessions/nadie/items/{}", b.id)).await;
        assert_eq!(code, 404);
        // Una ruta que solo se pide (como `…/items/{item}` en un nido de antes): 405. La web y la
        // app lo esconden entonces solo en ese dispositivo.
        let (code, _) = delete(format!("/api/v1/sessions/{id}/items")).await;
        assert_eq!(code, 405);
        // El otro sigue ahí.
        let (code, r) = get_json(addr, &format!("/api/v1/sessions/{id}/items/{}", b.id)).await;
        assert_eq!((code, r), (200, json!("dos")));
    }

    // ---------- El plan de la sesión ----------

    /// El resumen del plan va en la lista de sesiones, con un `rev` que sube con cada cambio; el
    /// plan entero, con sus horas, en `GET …/plan`; y tras reiniciar nido sigue ahí.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_plan_in_the_list_and_its_route() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let line = said_line("user", "u1", "hola", "2026-11-12T10:00:00Z");
        let (st, addr, id) = with_transcript(tmp.path(), &line).await;
        // Sin plan: no va el campo, y el plan da 404.
        let (_, list) = get_json(addr, "/api/v1/sessions").await;
        assert!(list[0].get("plan").is_none(), "{list}");
        let url = format!("/api/v1/sessions/{id}/plan");
        let (code, r) = get_json(addr, &url).await;
        assert_eq!(
            (code, r["error"].as_str()),
            (404, Some("this session has no plan"))
        );
        let (code, r) = get_json(addr, "/api/v1/sessions/nadie/plan").await;
        assert_eq!(
            (code, r["error"].as_str()),
            (404, Some("there is no session \"nadie\""))
        );

        let args: crate::plan::SetArgs = serde_json::from_value(json!({
            "title": "Migrar",
            "phases": [
                {"id": "f1", "name": "Uno", "tasks": [
                    {"id": "t1", "name": "Leer", "status": "done"},
                    {"id": "t2", "name": "Escribir", "status": "in_progress"}]},
                {"id": "f2", "name": "Dos", "tasks": [{"id": "t3", "name": "Probar"}]}]
        }))
        .unwrap();
        st.plans.set(&id, args, 1000).unwrap();
        plan_changed(&st, &id);
        let (_, list) = get_json(addr, "/api/v1/sessions").await;
        let plan = &list[0]["plan"];
        assert_eq!(plan["title"], "Migrar", "{list}");
        assert_eq!(
            [&plan["done"], &plan["total"], &plan["active"]],
            [1, 3, 1],
            "{list}"
        );
        assert_eq!([&plan["blocked"], &plan["failed"]], [0, 0]);
        assert_eq!(plan["current"], "Escribir");
        let rev = plan["rev"].as_u64().unwrap();

        // Un cambio de una tarea: sube `rev`.
        let t: crate::plan::TaskArgs =
            serde_json::from_value(json!({"id": "t2", "status": "done"})).unwrap();
        st.plans.update_task(&id, t, 2000).unwrap();
        plan_changed(&st, &id);
        let (_, list) = get_json(addr, "/api/v1/sessions").await;
        let plan = &list[0]["plan"];
        assert!(plan["rev"].as_u64().unwrap() > rev, "{list}");
        assert_eq!(plan["done"], 2);
        assert!(plan.get("current").is_none(), "{list}");

        // El plan entero, con horas (ms).
        let (code, r) = get_json(addr, &url).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(r["title"], "Migrar");
        assert_eq!(r["updated"], 2000);
        let t2 = &r["phases"][0]["tasks"][1];
        assert_eq!(t2["id"], "t2");
        assert_eq!(t2["status"], "done");
        assert_eq!(
            (&t2["started"], &t2["finished"]),
            (&json!(1000), &json!(2000))
        );
        let t3 = &r["phases"][1]["tasks"][0];
        assert_eq!(t3["status"], "pending");
        assert!(t3.get("started").is_none() && t3.get("finished").is_none());

        // Como tras reiniciar `nido serve`: otro estado sobre la misma carpeta lo lee del disco.
        let again = AppState::new(st.paths.clone(), Launcher::Detached, None, true).unwrap();
        again.scan().await;
        let v = again
            .views
            .borrow()
            .sessions
            .iter()
            .find(|v| v.id == id)
            .cloned()
            .unwrap();
        let p = v.plan.expect("el plan, tras reiniciar");
        assert_eq!(
            (p.title.as_deref(), p.done, p.total),
            (Some("Migrar"), 2, 3)
        );
    }

    fn said_line(kind: &str, uuid: &str, text: &str, ts: &str) -> String {
        let v = if kind == "user" {
            json!({"type":"user","uuid":uuid,"timestamp":ts,"message":{"content":text}})
        } else {
            json!({"type":"assistant","uuid":uuid,"timestamp":ts,"message":{"content":[{"type":"text","text":text}]}})
        };
        format!("{v}\n")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_search_route() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let first = said_line(
            "user",
            "u1",
            "¿Dónde está el CÓDIGO?",
            "2026-11-12T10:00:00Z",
        );
        let text = first.clone()
            + &said_line(
                "assistant",
                "a1",
                "El código está en src/",
                "2026-11-12T10:00:05Z",
            );
        let (_st, addr, id) = with_transcript(tmp.path(), &text).await;
        // Menos de 2 caracteres: 400.
        for q in ["", "a", "%20%20x%20", "%C3%A9"] {
            let (code, r) = get_json(addr, &format!("/api/v1/search?q={q}")).await;
            assert_eq!(code, 400, "{q}: {r}");
            assert_eq!(r["error"], "search for at least 2 characters");
        }
        let (code, r) = get_json(addr, "/api/v1/search?q=codigo").await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(r["truncated"], false);
        assert_eq!(r["sessions"], json!([]));
        assert_eq!(
            r["messages"],
            json!([
                {"session": id, "sid": "conv", "at": first.len(),
                 "id": "a1", "ts": crate::search::ts_ms("2026-11-12T10:00:05Z"),
                 "role": "assistant", "text": "El código está en src/", "hits": [[3, 9]]},
                {"session": id, "sid": "conv", "at": 0, "id": "u1",
                 "ts": crate::search::ts_ms("2026-11-12T10:00:00Z"),
                 "role": "user", "text": "¿Dónde está el CÓDIGO?", "hits": [[15, 21]]},
            ])
        );
        // `limit`, y las sesiones por su nombre, carpeta o directorio.
        let (code, r) = get_json(addr, "/api/v1/search?q=C%C3%B3digo&limit=1").await;
        assert_eq!(code, 200);
        assert_eq!(r["messages"].as_array().unwrap().len(), 1);
        assert_eq!(r["messages"][0]["id"], "a1");
        let (_, r) = get_json(addr, "/api/v1/search?q=TRAB").await;
        assert_eq!(
            (r["sessions"].clone(), r["messages"].clone()),
            (json!([id]), json!([]))
        );
        let (_, r) = get_json(addr, "/api/v1/search?q=web").await;
        assert_eq!(r["sessions"], json!([id]));
        // Un `limit` que no es un número: 400.
        let (code, _) = get_json(addr, "/api/v1/search?q=codigo&limit=x").await;
        assert_eq!(code, 400);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_chat_around_a_message() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let mut text = String::new();
        let mut starts = Vec::new();
        for i in 0..20 {
            starts.push(text.len() as u64);
            text += &said_line("user", &format!("u{i}"), &format!("mensaje {i}"), "");
        }
        let (_st, addr, id) = with_transcript(tmp.path(), &text).await;
        let chat = |q: String| {
            let id = id.clone();
            async move { get_json(addr, &format!("/api/v1/sessions/{id}/chat?{q}")).await }
        };
        let ids = |r: &serde_json::Value| -> Vec<String> {
            r["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["id"].as_str().unwrap().to_owned())
                .collect()
        };
        // Sin `around`, como siempre (y cada mensaje con su `at`).
        let (code, r) = chat("limit=2".into()).await;
        assert_eq!(code, 200);
        assert_eq!(ids(&r), ["u18", "u19"]);
        assert_eq!(r["items"][0]["at"], starts[18]);
        assert_eq!(r["truncated"], true);
        assert_eq!(r["offset"], text.len());
        // Alrededor de «mensaje 10».
        let (code, r) = chat(format!("around={}&before=2&after=3&sid=conv", starts[10])).await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(ids(&r), ["u8", "u9", "u10", "u11", "u12"]);
        assert_eq!(r["session_id"], "conv");
        assert_eq!(r["start"], starts[8]);
        assert_eq!(r["offset"], starts[13]);
        assert_eq!(
            (r["more_before"].clone(), r["more_after"].clone()),
            (json!(true), json!(true))
        );
        assert_eq!(
            (r["truncated"].clone(), r["reset"].clone()),
            (json!(true), json!(false))
        );
        assert_eq!(r["results"], json!([]));
        // Más arriba y más abajo.
        let (_, up) = chat(format!("around={}&before=3&after=0", starts[8])).await;
        assert_eq!(ids(&up), ["u5", "u6", "u7"]);
        let (_, down) = chat(format!("around={}&before=0&after=30", starts[13])).await;
        assert_eq!(ids(&down).len(), 7);
        assert_eq!(down["more_after"], false);
        assert_eq!(down["offset"], text.len());
        // Por defecto, 30 a cada lado.
        let (_, r) = chat(format!("around={}", starts[10])).await;
        assert_eq!(ids(&r).len(), 20);
        // Otra conversación: 409.
        let (code, r) = chat(format!("around={}&sid=otra", starts[10])).await;
        assert_eq!(code, 409, "{r}");
        // Un `at` que no es de ningún mensaje: lo que haya desde ahí.
        let (code, r) = chat(format!("around={}&before=0&after=1", starts[10] + 1)).await;
        assert_eq!((code, ids(&r)), (200, vec!["u11".to_owned()]));
    }
}
