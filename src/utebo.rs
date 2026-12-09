//! Sesiones de Claude Code con utebo/ia en vez de una cuenta de Claude,
//! como el script `claude-ia`: su propia configuración (`~/.claude-ia`), el servidor de utebo/ia
//! como API de Anthropic y una clave `sk-utebo-…`.
//!
//! - **La marca:** cada sesión lleva `Session::provider` con su modelo; su `ClaudeLink` apunta a
//!   `~/.claude-ia` (así no cuenta como de la cuenta de Claude: ver `server::default_account`).
//! - **La clave:** un secreto recordado del equipo (`equipo/utebo-ia`, ver `secrets.rs`), que solo
//!   lee el guardián al arrancar la sesión y le pone en su entorno (`session_env`): nunca en la
//!   orden, el registro, la vista ni los errores. Su versión (`{at, set}`, sin la clave) va aparte
//!   en `<state>/utebo.json`; borrarla deja la hora del borrado (lápida).
//! - **El reparto:** entre los equipos del grupo, por el canal cifrado entre nidos
//!   (`e2e::MODE_PEER`, método [`SYNC_METHOD`]). Primero solo la versión; la clave viaja solo a
//!   quien va por detrás, y gana la más nueva (también un borrado). Ver [`Utebo::sync_with`].
//! - **Los modelos:** `GET <url>/v1/models`, sin los de embeddings, con caché y la última lista
//!   conocida en disco.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// El servidor de utebo/ia, si no se dice otro con [`URL_ENV`].
pub const DEFAULT_URL: &str = "https://ia.utebo.net";
/// Otro servidor de utebo/ia (p. ej. uno de pruebas).
pub const URL_ENV: &str = "NIDO_UTEBO_URL";
/// El modelo de una sesión nueva, si no se elige otro.
pub const DEFAULT_MODEL: &str = "coder";
/// El modelo de las tareas pequeñas de Claude Code (el «haiku»), como en el script.
pub const FAST_MODEL: &str = "chat-fast";
/// Cómo empiezan las claves de utebo/ia.
pub const KEY_PREFIX: &str = "sk-utebo-";
/// El nombre del secreto recordado del equipo con la clave.
pub const KEY_SECRET: &str = "utebo-ia";
/// Quién la guardó, en la lista de secretos recordados.
const KEY_BY: &str = "utebo/ia";
/// La configuración de Claude Code de estas sesiones, en la carpeta del usuario.
pub const CONFIG_DIR: &str = ".claude-ia";
/// El método del canal entre nidos con el que se reparte la clave.
pub const SYNC_METHOD: &str = "utebo_key";
/// La versión de la API de Anthropic con la que se piden los modelos.
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Lo más largo que se acepta como clave.
const MAX_KEY: usize = 512;
/// Cuánto vale la lista de modelos antes de volver a pedirla; si falló, cuándo se reintenta.
const MODELS_TTL: Duration = Duration::from_secs(5 * 60);
const MODELS_RETRY: Duration = Duration::from_secs(30);
/// Lo más que se espera al servidor al comprobar una clave (la app espera 40 s a que se guarde)
/// y al pedir la lista para enseñarla (la app y la web esperan 20 s a `GET /api/v1/utebo`).
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const LIST_TIMEOUT: Duration = Duration::from_secs(8);
/// Lo más que se acepta por delante de nuestro reloj en una versión que llega: con una del futuro
/// lejano, esa clave ganaría siempre.
const FUTURE_MS: u64 = 24 * 3600 * 1000;

pub const MISSING_KEY: &str = "falta la clave de utebo/ia: ponla en el panel de cuentas";
pub const BAD_KEY: &str = "la clave de utebo/ia no es válida";
pub const BAD_FORMAT: &str = "la clave de utebo/ia tiene que empezar por sk-utebo-";
pub const BAD_MODEL: &str = "ese modelo de utebo/ia no existe";

/// De quién es la IA de una sesión de Claude que no usa una cuenta de Claude.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Provider {
    /// utebo/ia, con este modelo (`coder`, `glm`…).
    Utebo { model: String },
}

impl Provider {
    pub fn model(&self) -> &str {
        match self {
            Provider::Utebo { model } => model,
        }
    }
}

/// El servidor: el de [`URL_ENV`] (sin la `/` del final) o el de siempre.
pub fn base_url_from(v: Option<String>) -> String {
    v.map(|u| u.trim().trim_end_matches('/').to_owned())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| DEFAULT_URL.to_owned())
}

/// El de este proceso.
pub fn base_url() -> String {
    base_url_from(std::env::var(URL_ENV).ok())
}

/// `~/.claude-ia`.
pub fn config_dir(home: &Path) -> PathBuf {
    home.join(CONFIG_DIR)
}

/// Un id de modelo que se puede poner en el entorno y escribir en `/model <id>`: letras, cifras,
/// `.`, `_`, `:` y `-`, sin empezar por `-`; hasta 64.
pub fn valid_model(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// La clave sin espacios alrededor, si parece una de utebo/ia (va en una cabecera y en el
/// entorno: solo ASCII visible). El error nunca la lleva.
pub fn clean_key(raw: &str) -> Result<String, &'static str> {
    let key = raw.trim();
    let ok = key.len() > KEY_PREFIX.len()
        && key.len() <= MAX_KEY
        && key.starts_with(KEY_PREFIX)
        && key.bytes().all(|b| b.is_ascii_graphic());
    if ok {
        Ok(key.to_owned())
    } else {
        Err(BAD_FORMAT)
    }
}

/// Un modelo de utebo/ia.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
}

/// Por qué no se tiene la lista de modelos.
#[derive(Debug, PartialEq, Eq)]
pub enum CheckError {
    /// El servidor no acepta la clave (401 o 403).
    Unauthorized,
    /// Otra cosa (sin la clave ni la dirección).
    Other(String),
}

/// Los modelos que se pueden usar con Claude Code (sin los de embeddings), según el servidor
/// `base` con esta clave.
pub async fn fetch_models(
    http: &reqwest::Client,
    base: &str,
    key: &str,
    timeout: Duration,
) -> Result<Vec<Model>, CheckError> {
    let url = format!("{}/v1/models", base.trim_end_matches('/'));
    let resp = http
        .get(url)
        .header("x-api-key", key)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| {
            CheckError::Other(if e.is_timeout() {
                "utebo/ia no contesta".to_owned()
            } else {
                "no se pudo conectar con utebo/ia".to_owned()
            })
        })?;
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return Err(CheckError::Unauthorized);
    }
    if !resp.status().is_success() {
        return Err(CheckError::Other(format!(
            "utebo/ia contestó HTTP {status}"
        )));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|_| CheckError::Other("utebo/ia contestó algo que no se entiende".into()))?;
    let models = body["data"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|m| {
                    let id = m["id"].as_str()?;
                    if !valid_model(id) || id.to_ascii_lowercase().contains("embedding") {
                        return None;
                    }
                    let name = m["display_name"]
                        .as_str()
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .unwrap_or(id);
                    Some(Model {
                        id: id.to_owned(),
                        name: name.chars().take(80).collect(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(models)
}

/// La versión de la clave en este equipo: cuándo cambió (ms; 0: nunca supo nada) y si hay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub at: u64,
    pub set: bool,
}

/// Lo que se cuentan dos equipos ([`SYNC_METHOD`]): su versión y, solo si el otro va por detrás,
/// la clave; `need`: al que contesta le falta la clave (va por detrás) y la pide.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMsg {
    pub at: u64,
    #[serde(default)]
    pub set: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub need: bool,
}

/// Sin la clave: puede acabar en un registro.
impl std::fmt::Debug for KeyMsg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyMsg")
            .field("at", &self.at)
            .field("set", &self.set)
            .field("key", &self.key.as_ref().map(|_| "…"))
            .field("need", &self.need)
            .finish()
    }
}

impl KeyMsg {
    fn of(v: Version) -> Self {
        KeyMsg {
            at: v.at,
            set: v.set,
            key: None,
            need: false,
        }
    }
}

/// La lista de modelos que se conoce y cuándo volver a pedirla.
#[derive(Default)]
struct Models {
    list: Option<Vec<Model>>,
    next: Option<Instant>,
}

/// La clave y los modelos de utebo/ia de este equipo.
pub struct Utebo {
    secrets: Arc<crate::secrets::Store>,
    state_dir: PathBuf,
    base_url: Mutex<String>,
    http: reqwest::Client,
    models: Mutex<Models>,
    /// Pedir la lista, de una en una.
    fetching: tokio::sync::Mutex<()>,
    /// Cambiar la clave y su versión, de uno en uno.
    lock: Mutex<()>,
    changed: watch::Sender<u64>,
    /// Si ya se registró el MCP de nido en `~/.claude-ia` en este arranque de nido.
    pub mcp_registered: tokio::sync::Mutex<bool>,
}

impl Utebo {
    pub fn new(state_dir: &Path, secrets: Arc<crate::secrets::Store>, base_url: String) -> Self {
        Utebo {
            secrets,
            state_dir: state_dir.to_owned(),
            base_url: Mutex::new(base_url),
            http: crate::oauth::client(),
            models: Mutex::new(Models::default()),
            fetching: tokio::sync::Mutex::new(()),
            lock: Mutex::new(()),
            changed: watch::Sender::new(0),
            mcp_registered: tokio::sync::Mutex::new(false),
        }
    }

    pub fn base_url(&self) -> String {
        self.base_url.lock().expect("utebo").clone()
    }

    /// Para las pruebas: otro servidor.
    pub fn set_base_url(&self, url: &str) {
        *self.base_url.lock().expect("utebo") = base_url_from(Some(url.to_owned()));
        *self.models.lock().expect("utebo") = Models::default();
    }

    fn version_file(&self) -> PathBuf {
        self.state_dir.join("utebo.json")
    }

    fn models_file(&self) -> PathBuf {
        self.state_dir.join("utebo-models.json")
    }

    /// Avisa cada vez que cambia la clave (aquí o por otro equipo).
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// La clave, si este equipo la tiene.
    pub fn key(&self) -> Option<String> {
        read_key(&self.secrets)
    }

    pub fn has_key(&self) -> bool {
        self.key().is_some()
    }

    fn stored_version(&self) -> Version {
        std::fs::read(self.version_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// La versión de la clave aquí. Si se olvidó el secreto por otro lado (`nido secrets forget`),
    /// la misma: es un borrado solo de este equipo, sin lápida (no llega a los demás como
    /// borrado; aquí no hay clave que darles, y una más nueva del grupo sí entra).
    pub fn version(&self) -> Version {
        self.stored_version()
    }

    fn write_version(&self, v: Version) -> io::Result<()> {
        std::fs::create_dir_all(&self.state_dir)?;
        let json = serde_json::to_vec(&v).map_err(io::Error::other)?;
        crate::secrets::write_private(&self.version_file(), &json)
    }

    /// Guarda la clave (ya limpia) con la versión `at`, si es más nueva que la de aquí.
    /// Devuelve si se guardó.
    pub fn set_key(&self, key: &str, at: u64) -> io::Result<bool> {
        let key = clean_key(key).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let _one = self.lock.lock().expect("utebo");
        if at <= self.stored_version().at {
            return Ok(false);
        }
        self.secrets.save_team(
            KEY_SECRET,
            key.as_bytes(),
            crate::secrets::Remember::Always,
            KEY_BY,
            crate::registry::now_ms(),
        )?;
        self.write_version(Version { at, set: true })?;
        self.changed.send_modify(|n| *n += 1);
        Ok(true)
    }

    /// Borra la clave con la versión `at` (la lápida), si es más nueva que la de aquí.
    pub fn delete_key(&self, at: u64) -> io::Result<bool> {
        let _one = self.lock.lock().expect("utebo");
        if at <= self.stored_version().at {
            return Ok(false);
        }
        self.secrets.forget(KEY_SECRET)?;
        self.write_version(Version { at, set: false })?;
        self.changed.send_modify(|n| *n += 1);
        Ok(true)
    }

    /// Una versión para un cambio de aquí: ahora, o justo después de la que haya.
    pub fn next_at(&self) -> u64 {
        crate::registry::now_ms().max(self.stored_version().at + 1)
    }

    /// La clave del script `claude-ia` (`file`, `~/.config/claude-ia/clave`), una vez: si este
    /// equipo aún no sabe nada de la clave. Con la fecha del fichero como versión: una clave
    /// puesta (o borrada) después en el grupo le gana.
    pub fn import_legacy(&self, file: &Path) -> bool {
        if self.stored_version().at != 0 || self.has_key() {
            return false;
        }
        let Ok(meta) = std::fs::metadata(file) else {
            return false;
        };
        if !meta.is_file() || meta.len() > 2 * MAX_KEY as u64 {
            return false;
        }
        let Some(key) = std::fs::read_to_string(file)
            .ok()
            .and_then(|raw| clean_key(&raw).ok())
        else {
            return false;
        };
        let now = crate::registry::now_ms();
        let at = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(1, |d| d.as_millis() as u64)
            .clamp(1, now.max(1));
        self.set_key(&key, at).unwrap_or(false)
    }

    /// La lista que se conoce (la última que se trajo, también de antes de arrancar); sin
    /// ninguna, el modelo por defecto.
    pub fn known_models(&self) -> Vec<Model> {
        let mut m = self.models.lock().expect("utebo");
        if m.list.is_none() {
            m.list = std::fs::read(self.models_file())
                .ok()
                .and_then(|b| serde_json::from_slice::<Vec<Model>>(&b).ok())
                .filter(|l| !l.is_empty());
        }
        m.list.clone().unwrap_or_else(|| {
            vec![Model {
                id: DEFAULT_MODEL.into(),
                name: DEFAULT_MODEL.into(),
            }]
        })
    }

    fn remember_models(&self, list: &[Model]) {
        if list.is_empty() {
            return;
        }
        let mut m = self.models.lock().expect("utebo");
        m.list = Some(list.to_vec());
        m.next = Some(Instant::now() + MODELS_TTL);
        drop(m);
        if let Ok(json) = serde_json::to_vec(list) {
            let _ = std::fs::create_dir_all(&self.state_dir);
            let _ = crate::secrets::write_private(&self.models_file(), &json);
        }
    }

    /// Los modelos: los de la caché si aún vale; si no (y hay clave), se piden; sin red, la
    /// última lista conocida.
    pub async fn models(&self) -> Vec<Model> {
        let due = |s: &Self| {
            s.models
                .lock()
                .expect("utebo")
                .next
                .is_none_or(|n| Instant::now() >= n)
        };
        if due(self)
            && let Some(key) = self.key()
        {
            let _one = self.fetching.lock().await;
            if due(self) {
                match fetch_models(&self.http, &self.base_url(), &key, LIST_TIMEOUT).await {
                    Ok(list) if !list.is_empty() => self.remember_models(&list),
                    _ => {
                        self.models.lock().expect("utebo").next =
                            Some(Instant::now() + MODELS_RETRY);
                    }
                }
            }
        }
        self.known_models()
    }

    /// Comprueba una clave con el servidor (y, si vale, se queda con su lista de modelos).
    pub async fn check(&self, key: &str) -> Result<Vec<Model>, CheckError> {
        let list = fetch_models(&self.http, &self.base_url(), key, CHECK_TIMEOUT).await?;
        self.remember_models(&list);
        Ok(list)
    }

    /// Lo que contesta este equipo a otro que le cuenta su versión (`msg`): si la suya es más
    /// nueva, la toma (si es un borrado, ya; si no, con la clave, o pidiéndola con `need`); si es
    /// más vieja, le da la de aquí (con la clave, si hay).
    pub fn answer(&self, msg: KeyMsg) -> KeyMsg {
        let mine = self.version();
        if msg.at > crate::registry::now_ms() + FUTURE_MS {
            return KeyMsg::of(mine);
        }
        if msg.at > mine.at {
            if !msg.set {
                return match self.delete_key(msg.at) {
                    Ok(_) => KeyMsg::of(self.version()),
                    Err(_) => KeyMsg::of(mine),
                };
            }
            if let Some(key) = msg.key.as_deref().and_then(|k| clean_key(k).ok())
                && self.set_key(&key, msg.at).is_ok()
            {
                return KeyMsg::of(self.version());
            }
            return KeyMsg {
                need: true,
                ..KeyMsg::of(mine)
            };
        }
        let mut out = KeyMsg::of(mine);
        if msg.at < mine.at && mine.set {
            out.key = self.key();
        }
        out
    }

    /// Lo que se aprende de una respuesta: su versión, si es más nueva. `true` si cambió algo.
    fn adopt(&self, reply: &KeyMsg) -> bool {
        if reply.at <= self.version().at || reply.at > crate::registry::now_ms() + FUTURE_MS {
            return false;
        }
        if !reply.set {
            return self.delete_key(reply.at).unwrap_or(false);
        }
        match reply.key.as_deref().and_then(|k| clean_key(k).ok()) {
            Some(key) => self.set_key(&key, reply.at).unwrap_or(false),
            None => false,
        }
    }

    /// Se pone de acuerdo con otro equipo (`call` le manda un mensaje y trae su respuesta):
    /// primero solo la versión; si el otro dice que le falta, la clave. Devuelve si aquí cambió
    /// algo.
    pub async fn sync_with<F, Fut>(&self, call: F) -> Result<bool, String>
    where
        F: Fn(KeyMsg) -> Fut,
        Fut: std::future::Future<Output = Result<KeyMsg, String>>,
    {
        let mine = self.version();
        let reply = call(KeyMsg::of(mine)).await?;
        if reply.need && mine.set {
            if let Some(key) = self.key() {
                let second = call(KeyMsg {
                    key: Some(key),
                    ..KeyMsg::of(mine)
                })
                .await?;
                return Ok(self.adopt(&second));
            }
            return Ok(false);
        }
        Ok(self.adopt(&reply))
    }
}

/// Lo que se quita del entorno de una sesión de utebo/ia: la clave de la API de Anthropic que
/// tuviera el usuario ganaría a la de utebo/ia (el script hace `unset`).
pub const UNSET: [&str; 1] = ["ANTHROPIC_API_KEY"];

/// El entorno con el que arranca una sesión de utebo/ia (`None`: no es de utebo/ia), como el
/// script `claude-ia`, con la clave leída ahora del secreto; sin clave, por qué no arranca. Solo
/// para el entorno del proceso: la clave no va nunca en la orden.
pub fn session_env(
    paths: &crate::launch::Paths,
    session: &crate::registry::Session,
) -> Option<Result<Vec<(String, String)>, &'static str>> {
    let provider = session.provider.as_ref()?;
    session.claude.as_ref()?;
    let secrets = crate::secrets::Store::new(paths.state.join("secrets"));
    let Some(key) = read_key(&secrets) else {
        return Some(Err(MISSING_KEY));
    };
    let dir = session
        .claude
        .as_ref()
        .and_then(|l| l.config_dir.clone())
        .unwrap_or_else(|| config_dir(&paths.home));
    let model = Some(provider.model())
        .filter(|m| valid_model(m))
        .unwrap_or(DEFAULT_MODEL);
    let mut env = vec![
        (
            "CLAUDE_CONFIG_DIR".to_owned(),
            dir.to_string_lossy().into_owned(),
        ),
        ("ANTHROPIC_BASE_URL".to_owned(), base_url()),
        ("ANTHROPIC_AUTH_TOKEN".to_owned(), key),
    ];
    for k in [
        "ANTHROPIC_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
    ] {
        env.push((k.to_owned(), model.to_owned()));
    }
    for k in [
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_SMALL_FAST_MODEL",
    ] {
        env.push((k.to_owned(), FAST_MODEL.to_owned()));
    }
    env.push((
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_owned(),
        "1".to_owned(),
    ));
    Some(Ok(env))
}

/// Cambia el modelo de la sesión de utebo/ia que se ve en `scr`: escribe `/model <id>` en su caja
/// vacía y Enter (el menú de `/model` no tiene los modelos de utebo/ia). Con Claude trabajando, o
/// un menú o algo escrito en la caja, nada.
pub async fn type_model<R, W>(scr: &mut crate::prompt::Screen<R, W>, id: &str) -> Result<(), String>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    if !valid_model(id) {
        return Err(BAD_MODEL.into());
    }
    if crate::prompt::working(&scr.screen().await?) {
        return Err("Claude está trabajando: espera a que termine".into());
    }
    crate::prompt::send_message(scr, &format!("/model {id}")).await
}

/// Lo que contesta este nido a otro equipo del grupo que le cuenta su versión de la clave
/// ([`SYNC_METHOD`], ver [`Utebo::answer`]). Lo que no se entiende, 400, sin repetirlo (podría
/// llevar la clave).
pub async fn peer_answer(
    st: &crate::server::AppState,
    params: serde_json::Value,
) -> crate::e2e::PeerResult {
    let msg: KeyMsg = serde_json::from_value(params)
        .map_err(|_| (400, "petición no válida de la clave de utebo/ia".to_owned()))?;
    let utebo = st.utebo.clone();
    let reply = tokio::task::spawn_blocking(move || utebo.answer(msg))
        .await
        .map_err(|e| (500, e.to_string()))?;
    serde_json::to_value(reply).map_err(|e| (500, e.to_string()))
}

/// Se pone de acuerdo sobre la clave con cada equipo del grupo, por el canal entre nidos. Con
/// uno que no contesta o no lo conoce (un nido de antes), nada: se dice una vez y ya se repetirá.
pub async fn sync(st: &crate::server::AppState) {
    for m in st.group.others() {
        let r = st
            .utebo
            .sync_with(|msg| {
                let m = &m;
                async move {
                    let params = serde_json::to_value(&msg).map_err(|e| e.to_string())?;
                    let reply = st
                        .peer_member(m, SYNC_METHOD, params)
                        .await
                        .map_err(|(_, e)| e)?;
                    serde_json::from_value::<KeyMsg>(reply)
                        .map_err(|_| "contestó algo que no se entiende".to_owned())
                }
            })
            .await;
        if let Err(e) = r {
            sync_failed(&m, &e);
        }
    }
}

/// Que no se pudo con `m`: una vez por equipo y error en cada arranque.
fn sync_failed(m: &crate::group::Member, e: &str) {
    static SAID: std::sync::LazyLock<Mutex<std::collections::HashSet<(String, String)>>> =
        std::sync::LazyLock::new(Default::default);
    if SAID
        .lock()
        .expect("utebo")
        .insert((m.id.clone(), e.to_owned()))
    {
        eprintln!(
            "nido: no se pudo repartir la clave de utebo/ia con {}: {e}",
            crate::mcp_api::Machine::name_of(m)
        );
    }
}

/// Lo más que se espera, al azar, al conectar con el hub o al cambiar el grupo: todos se enteran
/// a la vez y, sin esperar, se hablarían todos con todos en el mismo momento.
const SYNC_JITTER_MS: u64 = 5_000;

fn jitter() -> Duration {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        return Duration::ZERO;
    }
    Duration::from_millis(u64::from_le_bytes(b) % (SYNC_JITTER_MS + 1))
}

/// La clave de utebo/ia en todos los equipos del grupo: al arrancar, importa la del script
/// `claude-ia` (una vez; no en un nido de pruebas, con `NIDO_HOME`), y se pone de acuerdo con los
/// demás con cada cambio de aquí (enseguida), al conectar con el hub y cuando entra o sale un
/// equipo del grupo (tras una espera al azar) y cada 5 min.
pub fn spawn(st: Arc<crate::server::AppState>) {
    tokio::spawn(async move {
        if std::env::var_os("NIDO_HOME").is_none() {
            let file = st
                .paths
                .home
                .join(".config")
                .join("claude-ia")
                .join("clave");
            let utebo = st.utebo.clone();
            if let Ok(true) = tokio::task::spawn_blocking(move || utebo.import_legacy(&file)).await
            {
                eprintln!("nido: importada la clave de utebo/ia del script claude-ia");
            }
        }
        let mut tick = tokio::time::interval(Duration::from_secs(300));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut changes = st.utebo.subscribe();
        let mut status = st.hub.status.subscribe();
        let mut revision = st.group.subscribe();
        let ids = |st: &crate::server::AppState| -> Vec<String> {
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
                    // Por si vienen varios juntos.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    changes.borrow_and_update();
                }
                r = status.changed() => {
                    if r.is_err() {
                        return;
                    }
                    let was = std::mem::replace(&mut connected, status.borrow_and_update().connected);
                    if was || !connected {
                        continue;
                    }
                    tokio::time::sleep(jitter()).await;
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
                    tokio::time::sleep(jitter()).await;
                }
            }
            if st.hub.status.borrow().connected && !st.group.others().is_empty() {
                sync(&st).await;
            }
        }
    });
}

/// La clave guardada en estos secretos, si la hay.
fn read_key(secrets: &crate::secrets::Store) -> Option<String> {
    let path = secrets.remembered(KEY_SECRET, crate::registry::now_ms())?;
    let raw = std::fs::read_to_string(path).ok()?;
    clean_key(&raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::Arc;

    const KEY: &str = "sk-utebo-0123456789abcdef";

    /// Un `/v1/models` de prueba: con `KEY` en `x-api-key` (y `anthropic-version`), la lista;
    /// con otra, 401. Cuenta las peticiones.
    async fn fake_models(list: Value) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use axum::http::{HeaderMap, StatusCode};
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = hits.clone();
        let app = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(move |headers: HeaderMap| {
                let (list, seen) = (list.clone(), seen.clone());
                async move {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
                    if h("x-api-key") != Some(KEY) || h("anthropic-version").is_none() {
                        return (StatusCode::UNAUTHORIZED, axum::Json(json!({})));
                    }
                    (StatusCode::OK, axum::Json(list))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/"), hits)
    }

    fn the_list() -> Value {
        json!({"data": [
            {"id": "coder", "display_name": "Coder"},
            {"id": "glm", "display_name": "GLM"},
            {"id": "qwen3-embedding", "display_name": "Qwen3 Embedding"},
            {"id": "chat-fast"},
            {"id": "mal id; rm -rf", "display_name": "x"},
        ]})
    }

    fn ids(models: &[Model]) -> Vec<&str> {
        models.iter().map(|m| m.id.as_str()).collect()
    }

    fn utebo(dir: &std::path::Path, url: &str) -> Utebo {
        let secrets = Arc::new(crate::secrets::Store::new(dir.join("secrets")));
        Utebo::new(dir, secrets, url.to_owned())
    }

    #[test]
    fn the_server_and_the_names() {
        assert_eq!(base_url_from(None), "https://ia.utebo.net");
        assert_eq!(base_url_from(Some("  ".into())), "https://ia.utebo.net");
        assert_eq!(
            base_url_from(Some(" http://otro:8080/ ".into())),
            "http://otro:8080"
        );
        assert_eq!(
            config_dir(std::path::Path::new("/h")),
            std::path::PathBuf::from("/h/.claude-ia")
        );
        for ok in ["coder", "glm", "chat-fast", "qwen3.5", "a:b_c"] {
            assert!(valid_model(ok), "{ok}");
        }
        for bad in [
            "",
            "-x",
            "con espacio",
            "a/b",
            "x\ny",
            &"x".repeat(65),
            "glm;ls",
        ] {
            assert!(!valid_model(bad), "{bad:?}");
        }
    }

    /// La clave, limpia; si no vale, por qué, sin repetirla.
    #[test]
    fn keys_are_checked_without_echoing_them() {
        assert_eq!(clean_key(&format!(" {KEY}\n")).unwrap(), KEY);
        for bad in [
            "",
            "sk-ant-123456",
            "sk-utebo-",
            "sk-utebo-a b",
            "sk-utebo-ñ",
        ] {
            // Siempre el mismo texto: nada de lo escrito.
            assert_eq!(clean_key(bad).unwrap_err(), BAD_FORMAT);
        }
        assert!(clean_key(&format!("sk-utebo-{}", "x".repeat(600))).is_err());
    }

    #[tokio::test]
    async fn the_models_come_from_the_server_without_embeddings() {
        let (url, hits) = fake_models(the_list()).await;
        let http = crate::oauth::client();
        let models = fetch_models(&http, &url, KEY, LIST_TIMEOUT).await.unwrap();
        assert_eq!(ids(&models), ["coder", "glm", "chat-fast"]);
        assert_eq!(models[1].name, "GLM");
        // Sin nombre, el id.
        assert_eq!(models[2].name, "chat-fast");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Otra clave: no vale.
        assert!(matches!(
            fetch_models(&http, &url, "sk-utebo-otra", LIST_TIMEOUT).await,
            Err(CheckError::Unauthorized)
        ));
        // Sin red: el error no lleva ni la clave ni la dirección.
        match fetch_models(&http, "http://127.0.0.1:9", KEY, LIST_TIMEOUT).await {
            Err(CheckError::Other(e)) => {
                assert!(!e.contains(KEY) && !e.contains("127.0.0.1"), "{e}")
            }
            _ => panic!("tenía que fallar"),
        }
    }

    /// La lista se guarda: con la caché aún buena no se pregunta, y sin red (o sin clave) queda la
    /// última conocida, también en un nido nuevo. Sin ninguna, `coder`.
    #[tokio::test]
    async fn the_last_known_models_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let (url, hits) = fake_models(the_list()).await;
        let u = utebo(tmp.path(), &url);
        assert_eq!(ids(&u.known_models()), ["coder"]);
        assert_eq!(
            ids(&u.models().await),
            ["coder"],
            "sin clave no se pregunta"
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        u.set_key(KEY, 10).unwrap();
        assert_eq!(ids(&u.models().await), ["coder", "glm", "chat-fast"]);
        assert_eq!(ids(&u.models().await), ["coder", "glm", "chat-fast"]);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Otro nido con la misma carpeta y sin servidor: la de antes.
        let again = utebo(tmp.path(), "http://127.0.0.1:9");
        assert_eq!(ids(&again.models().await), ["coder", "glm", "chat-fast"]);
        assert_eq!(ids(&again.known_models()), ["coder", "glm", "chat-fast"]);
    }

    /// La clave, como secreto recordado del equipo; su versión aparte y sin ella. Borrar deja
    /// lápida: una clave más vieja ya no entra.
    #[test]
    fn the_key_and_its_version() {
        let tmp = tempfile::tempdir().unwrap();
        let u = utebo(tmp.path(), "http://127.0.0.1:9");
        assert_eq!(u.version(), Version { at: 0, set: false });
        assert!(u.key().is_none());
        assert!(u.set_key(KEY, 100).unwrap());
        assert_eq!(u.key().as_deref(), Some(KEY));
        assert_eq!(u.version(), Version { at: 100, set: true });
        let state = std::fs::read_to_string(tmp.path().join("utebo.json")).unwrap();
        assert!(!state.contains(KEY), "{state}");
        let file = tmp.path().join("secrets/equipo").join(KEY_SECRET);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), KEY);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Más vieja: no.
        assert!(!u.set_key("sk-utebo-vieja", 50).unwrap());
        assert_eq!(u.key().as_deref(), Some(KEY));
        assert!(u.delete_key(200).unwrap());
        assert!(u.key().is_none());
        assert_eq!(
            u.version(),
            Version {
                at: 200,
                set: false
            }
        );
        assert!(!u.set_key(KEY, 150).unwrap());
        assert!(u.key().is_none());
        // Olvidada desde `nido secrets forget`: aquí no hay clave, sin lápida (la versión es la
        // misma: no se reparte como un borrado); una más nueva sí entra.
        assert!(u.set_key(KEY, 300).unwrap());
        let secrets = crate::secrets::Store::new(tmp.path().join("secrets"));
        assert!(secrets.forget(KEY_SECRET).unwrap());
        assert!(u.key().is_none());
        assert_eq!(u.version(), Version { at: 300, set: true });
        let behind = utebo(&tmp.path().join("otro"), "http://127.0.0.1:9");
        behind.set_key(KEY, 250).unwrap();
        let reply = u.answer(KeyMsg {
            at: 250,
            set: true,
            key: None,
            need: false,
        });
        assert!(reply.set && reply.key.is_none(), "{reply:?}");
        assert!(!behind.adopt(&reply));
        assert_eq!(behind.key().as_deref(), Some(KEY));
        assert!(u.set_key(KEY, 400).unwrap());
        assert_eq!(u.key().as_deref(), Some(KEY));
    }

    /// `~/.config/claude-ia/clave` entra una vez, con la fecha del fichero, si este equipo no
    /// sabía nada de la clave.
    #[test]
    fn the_script_key_is_imported_once() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("config/claude-ia/clave");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let u = utebo(tmp.path(), "http://127.0.0.1:9");
        // Sin fichero, o con uno que no es una clave: nada.
        assert!(!u.import_legacy(&file));
        std::fs::write(&file, "otra cosa\n").unwrap();
        assert!(!u.import_legacy(&file));
        assert!(u.key().is_none());
        std::fs::write(&file, format!("{KEY}\n")).unwrap();
        let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert!(u.import_legacy(&file));
        assert_eq!(u.key().as_deref(), Some(KEY));
        assert_eq!(
            u.version(),
            Version {
                at: 1_700_000_000_000,
                set: true
            }
        );
        // Borrada después: no vuelve.
        u.delete_key(crate::registry::now_ms()).unwrap();
        assert!(!u.import_legacy(&file));
        assert!(u.key().is_none());
    }

    /// Lo que se cuentan dos equipos (`answer` y `sync_with`): solo la versión, y la clave solo a
    /// quien va por detrás. Gana la más nueva, también un borrado.
    #[tokio::test]
    async fn two_machines_agree_on_the_key() {
        let tmp = tempfile::tempdir().unwrap();
        let a = Arc::new(utebo(&tmp.path().join("a"), "http://127.0.0.1:9"));
        let b = Arc::new(utebo(&tmp.path().join("b"), "http://127.0.0.1:9"));
        let sent: Arc<std::sync::Mutex<Vec<KeyMsg>>> = Default::default();
        let to_b = |b: Arc<Utebo>, sent: Arc<std::sync::Mutex<Vec<KeyMsg>>>| {
            move |m: KeyMsg| {
                let (b, sent) = (b.clone(), sent.clone());
                async move {
                    sent.lock().unwrap().push(m.clone());
                    Ok::<_, String>(b.answer(m))
                }
            }
        };
        // Ninguno sabe nada: no viaja nada.
        assert!(!a.sync_with(to_b(b.clone(), sent.clone())).await.unwrap());
        assert!(sent.lock().unwrap().iter().all(|m| m.key.is_none()));

        // A la tiene: primero solo la versión, B dice que le falta y entonces va.
        a.set_key(KEY, 100).unwrap();
        sent.lock().unwrap().clear();
        a.sync_with(to_b(b.clone(), sent.clone())).await.unwrap();
        assert_eq!(b.key().as_deref(), Some(KEY));
        assert_eq!(b.version(), Version { at: 100, set: true });
        {
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert!(sent[0].key.is_none());
            assert_eq!(sent[1].key.as_deref(), Some(KEY));
        }
        // Ya iguales: sin la clave.
        sent.lock().unwrap().clear();
        assert!(!a.sync_with(to_b(b.clone(), sent.clone())).await.unwrap());
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert!(sent.lock().unwrap()[0].key.is_none());

        // B la cambia: A la trae al preguntar (viene en la respuesta).
        b.set_key("sk-utebo-nueva", 200).unwrap();
        assert!(a.sync_with(to_b(b.clone(), sent.clone())).await.unwrap());
        assert_eq!(a.key().as_deref(), Some("sk-utebo-nueva"));

        // A la borra: a B le llega el borrado, sin clave.
        a.delete_key(300).unwrap();
        sent.lock().unwrap().clear();
        a.sync_with(to_b(b.clone(), sent.clone())).await.unwrap();
        assert!(b.key().is_none());
        assert_eq!(
            b.version(),
            Version {
                at: 300,
                set: false
            }
        );
        assert!(sent.lock().unwrap().iter().all(|m| m.key.is_none()));

        // Un equipo que se une después, aunque tuviera la del script (más vieja), la recibe… y
        // aquí el borrado.
        let c = Arc::new(utebo(&tmp.path().join("c"), "http://127.0.0.1:9"));
        c.set_key(KEY, 50).unwrap();
        a.sync_with(to_b(c.clone(), sent.clone())).await.unwrap();
        assert!(c.key().is_none());

        // Una hora del futuro lejano no gana.
        let far = crate::registry::now_ms() + 30 * 24 * 3600 * 1000;
        let r = b.answer(KeyMsg {
            at: far,
            set: true,
            key: Some(KEY.into()),
            need: false,
        });
        assert!(b.key().is_none());
        assert_eq!(r.at, 300);
    }

    /// El modelo de utebo/ia se cambia escribiendo `/model <id>` en la caja; trabajando o con un
    /// menú en pantalla, no se escribe nada.
    #[tokio::test(start_paused = true)]
    async fn the_model_is_typed_into_the_box() {
        use crate::prompt::fake;
        let c = Arc::new(std::sync::Mutex::new(fake::Claude::default()));
        let mut scr = fake::screen_of(&c);
        assert_eq!(type_model(&mut scr, "glm").await, Ok(()));
        assert!(
            c.lock().unwrap().log.iter().any(|l| l == "❯ /model glm"),
            "{:?}",
            c.lock().unwrap().log
        );
        assert_eq!(
            type_model(&mut scr, "glm; ls").await,
            Err(BAD_MODEL.to_owned())
        );
        for busy in [true, false] {
            let c = Arc::new(std::sync::Mutex::new(fake::Claude::default()));
            if busy {
                c.lock().unwrap().working = true;
            } else {
                c.lock().unwrap().permission = true;
            }
            let mut scr = fake::screen_of(&c);
            assert!(type_model(&mut scr, "glm").await.is_err());
            assert!(c.lock().unwrap().keys.is_empty(), "{busy}");
        }
    }

    /// Lo que se manda entre equipos nunca enseña la clave al depurar.
    #[test]
    fn key_messages_do_not_print_the_key() {
        let m = KeyMsg {
            at: 1,
            set: true,
            key: Some(KEY.into()),
            need: false,
        };
        assert!(!format!("{m:?}").contains(KEY));
    }
}
