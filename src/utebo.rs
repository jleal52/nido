//! Sesiones de Claude Code con utebo/ia en vez de una cuenta de Claude,
//! como el script `claude-ia`: su propia configuración (`~/.claude-ia`), el servidor de utebo/ia
//! como API de Anthropic y una clave `sk-utebo-…`.
//!
//! - **La marca:** cada sesión lleva `Session::provider` con su modelo; su `ClaudeLink` apunta a
//!   `~/.claude-ia` (así no cuenta como de la cuenta de Claude: ver `server::default_account`).
//! - **La clave:** en su propio fichero (`<state>/secrets/utebo/clave`, 0600), fuera de los
//!   secretos que piden las sesiones (ni `secret`, ni `nido secrets run`, ni la lista la ven), pero
//!   dentro de la carpeta que ningún Claude de nido puede leer. Al arrancar la sesión, el
//!   guardián comprueba que está, y `nido utebo-exec` (tras el perfil de la shell de login) la
//!   pone en el entorno de Claude (`session_env`): nunca en la orden, la shell, el registro, la
//!   vista ni los errores. Su versión (`{at, set, fp}`, sin la clave) va a su lado
//!   (`secrets/utebo/version.json`); borrarla deja la hora del borrado (lápida).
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
/// La ventana de contexto que Claude Code da a los modelos de utebo/ia si `/v1/models` no la
/// dice (Claude Code no los conoce y supondría 1M): una prudente, que se cambia con
/// [`CONTEXT_ENV`].
pub const DEFAULT_CONTEXT: u64 = 128_000;
/// Otra ventana de contexto por defecto (en tokens).
pub const CONTEXT_ENV: &str = "NIDO_UTEBO_CONTEXT";
/// Lo que se acepta como ventana de contexto (de `/v1/models` o de [`CONTEXT_ENV`]).
const CONTEXT_RANGE: std::ops::RangeInclusive<u64> = 8_000..=10_000_000;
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
pub const NO_CLAUDE: &str = "una sesión de utebo/ia tiene que ser de Claude";
pub const NO_EXE: &str = "no se encuentra el ejecutable de nido";
pub const CHANGED_MEANWHILE: &str =
    "la clave de utebo/ia acaba de cambiar desde otro equipo: vuelve a mirarla";

/// El aviso tras cambiar la clave (`set`: puesta; si no, quitada) con `n` sesiones de utebo/ia en
/// marcha en este equipo.
pub fn running_notice(set: bool, n: usize) -> String {
    if set {
        format!(
            "las sesiones de utebo/ia en marcha ({n}) siguen con la clave anterior hasta que se reinicien"
        )
    } else {
        format!(
            "las sesiones de utebo/ia en marcha ({n}) siguen con la clave hasta que se reinicien"
        )
    }
}

/// Dónde guarda este equipo la clave (`state`: la carpeta de estado de nido).
pub fn key_file(state: &Path) -> PathBuf {
    state.join("secrets").join("utebo").join("clave")
}

/// La huella corta de una clave (8 cifras hex de su SHA-256): para desempatar dos versiones con
/// la misma hora sin enseñar la clave.
pub fn fingerprint(key: &str) -> String {
    use sha2::Digest;
    let d = sha2::Sha256::digest(key.as_bytes());
    d[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// La ventana de contexto por defecto: la de [`CONTEXT_ENV`] si vale, o [`DEFAULT_CONTEXT`].
pub fn default_context_from(v: Option<String>) -> u64 {
    v.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| CONTEXT_RANGE.contains(n))
        .unwrap_or(DEFAULT_CONTEXT)
}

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
    /// Su ventana de contexto (tokens), si `/v1/models` la dice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
}

/// El cliente HTTP para utebo/ia: sin seguir redirecciones (la clave va en una cabecera, y a
/// otro sitio no tiene que ir).
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("nido/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(CHECK_TIMEOUT)
        .build()
        .expect("cliente HTTP")
}

/// La ventana de contexto que dice `/v1/models` de un modelo (según el servidor, con un nombre u
/// otro), si es razonable.
fn context_of(m: &serde_json::Value) -> Option<u64> {
    [
        "max_input_tokens",
        "context_window",
        "context_length",
        "max_model_len",
    ]
    .iter()
    .find_map(|k| m[*k].as_u64())
    .filter(|n| CONTEXT_RANGE.contains(n))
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
                        context: context_of(m),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(models)
}

/// La versión de la clave en este equipo: cuándo cambió (ms; 0: nunca supo nada), si hay y su
/// huella ([`fingerprint`]; vacía sin clave).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub at: u64,
    pub set: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fp: String,
}

impl Version {
    /// Con qué se comparan: la hora; a la misma hora, un borrado gana a una clave, y de dos claves
    /// la de huella mayor. Así dos equipos que la cambian a la vez acaban con la misma.
    fn rank(&self) -> (u64, bool, &str) {
        (self.at, !self.set, &self.fp)
    }

    pub fn newer_than(&self, other: &Version) -> bool {
        self.rank() > other.rank()
    }
}

/// Lo que se cuentan dos equipos ([`SYNC_METHOD`]): su versión y, solo si el otro va por detrás,
/// la clave; `need`: al que contesta le falta la clave (va por detrás) y la pide.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMsg {
    pub at: u64,
    #[serde(default)]
    pub set: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fp: String,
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
            .field("fp", &self.fp)
            .field("key", &self.key.as_ref().map(|_| "…"))
            .field("need", &self.need)
            .finish()
    }
}

impl KeyMsg {
    fn of(v: &Version) -> Self {
        KeyMsg {
            at: v.at,
            set: v.set,
            fp: v.fp.clone(),
            key: None,
            need: false,
        }
    }

    fn version(&self) -> Version {
        Version {
            at: self.at,
            set: self.set,
            fp: if self.set {
                self.fp.clone()
            } else {
                String::new()
            },
        }
    }
}

/// La lista de modelos que se conoce y cuándo volver a pedirla.
#[derive(Default)]
struct Models {
    list: Option<Vec<Model>>,
    next: Option<Instant>,
}

/// Cómo fue importar la clave del script `claude-ia` ([`Utebo::import_legacy`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Import {
    /// Importada.
    Done,
    /// Nada que importar (ya hay versión aquí, no hay fichero, no es una clave o utebo/ia no la
    /// acepta): no se vuelve a intentar.
    Nothing,
    /// No se pudo comprobar con utebo/ia: más tarde.
    Later,
}

/// La clave y los modelos de utebo/ia de este equipo.
pub struct Utebo {
    state_dir: PathBuf,
    key_file: PathBuf,
    /// Si hay clave (para no leer el fichero en cada vista); `None`: aún no se ha mirado.
    has: Mutex<Option<bool>>,
    base_url: Mutex<String>,
    http: reqwest::Client,
    models: Mutex<Models>,
    /// Pedir la lista, de una en una.
    fetching: tokio::sync::Mutex<()>,
    /// Cambiar la clave y su versión, de uno en uno.
    lock: Mutex<()>,
    changed: watch::Sender<u64>,
    /// Si ya está registrado el MCP de nido en `~/.claude-ia` en este arranque de nido (y, con el
    /// cerrojo, que se registra de uno en uno: ver `server::register_utebo_mcp`).
    pub mcp_registered: tokio::sync::Mutex<bool>,
}

impl Utebo {
    /// `state_dir`: la carpeta de estado de nido (la clave va en [`key_file`]).
    pub fn new(state_dir: &Path, base_url: String) -> Self {
        Utebo {
            state_dir: state_dir.to_owned(),
            key_file: key_file(state_dir),
            has: Mutex::new(None),
            base_url: Mutex::new(base_url),
            http: http_client(),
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

    /// La versión, junto a la clave: lleva su huella, y nada derivado de la clave va fuera de la
    /// carpeta que ningún Claude de nido puede leer.
    fn version_file(&self) -> PathBuf {
        self.key_dir().join("version.json")
    }

    fn key_dir(&self) -> &Path {
        self.key_file.parent().expect("carpeta de la clave")
    }

    /// La carpeta de la clave (y `secrets/`), creada y solo para el usuario.
    fn private_key_dir(&self) -> io::Result<()> {
        let dir = self.key_dir();
        crate::sys::create_private_dir_all(dir)?;
        if let Some(secrets) = dir.parent() {
            crate::sys::private_dir(secrets)?;
        }
        crate::sys::private_dir(dir)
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
        let key = read_key(&self.key_file);
        *self.has.lock().expect("utebo") = Some(key.is_some());
        key
    }

    /// Si este equipo tiene la clave (sin leerla cada vez).
    pub fn has_key(&self) -> bool {
        let known = *self.has.lock().expect("utebo");
        known.unwrap_or_else(|| self.key().is_some())
    }

    fn stored_version(&self) -> Version {
        std::fs::read(self.version_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// La versión de la clave aquí.
    pub fn version(&self) -> Version {
        self.stored_version()
    }

    fn write_version(&self, v: &Version) -> io::Result<()> {
        self.private_key_dir()?;
        let json = serde_json::to_vec(v).map_err(io::Error::other)?;
        crate::secrets::write_private(&self.version_file(), &json)
    }

    /// La clave en su fichero, con sus carpetas solo para el usuario.
    fn write_key(&self, key: &str) -> io::Result<()> {
        self.private_key_dir()?;
        crate::sys::write_private_atomic(&self.key_file, key.as_bytes())
    }

    /// Guarda la clave (ya limpia) con la versión `at`, si es más nueva que la de aquí.
    /// Devuelve si se guardó. Toca el disco: fuera de los hilos de tokio.
    pub fn set_key(&self, key: &str, at: u64) -> io::Result<bool> {
        let key = clean_key(key).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let _one = self.lock.lock().expect("utebo");
        let new = Version {
            at,
            set: true,
            fp: fingerprint(&key),
        };
        if !new.newer_than(&self.stored_version()) {
            return Ok(false);
        }
        self.write_key(&key)?;
        self.write_version(&new)?;
        *self.has.lock().expect("utebo") = Some(true);
        self.changed.send_modify(|n| *n += 1);
        Ok(true)
    }

    /// Borra la clave con la versión `at` (la lápida), si es más nueva que la de aquí.
    pub fn delete_key(&self, at: u64) -> io::Result<bool> {
        let _one = self.lock.lock().expect("utebo");
        let new = Version {
            at,
            set: false,
            fp: String::new(),
        };
        if !new.newer_than(&self.stored_version()) {
            return Ok(false);
        }
        match std::fs::remove_file(&self.key_file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        self.write_version(&new)?;
        *self.has.lock().expect("utebo") = Some(false);
        self.changed.send_modify(|n| *n += 1);
        Ok(true)
    }

    /// Una versión para un cambio de aquí: ahora, o justo después de la que haya.
    pub fn next_at(&self) -> u64 {
        crate::registry::now_ms().max(self.stored_version().at + 1)
    }

    /// La clave del script `claude-ia` (`file`, `~/.config/claude-ia/clave`), si este equipo aún
    /// no sabe nada de la clave y utebo/ia la acepta. Con la versión más vieja posible (1): una
    /// clave puesta (o borrada) en el grupo le gana siempre.
    pub async fn import_legacy(&self, file: &Path) -> Import {
        if self.stored_version().at != 0 || self.has_key() {
            return Import::Nothing;
        }
        let Ok(meta) = std::fs::metadata(file) else {
            return Import::Nothing;
        };
        if !meta.is_file() || meta.len() > 2 * MAX_KEY as u64 {
            return Import::Nothing;
        }
        let Some(key) = std::fs::read_to_string(file)
            .ok()
            .and_then(|raw| clean_key(&raw).ok())
        else {
            return Import::Nothing;
        };
        match self.check(&key).await {
            Ok(_) => {}
            Err(CheckError::Unauthorized) => return Import::Nothing,
            Err(CheckError::Other(_)) => return Import::Later,
        }
        // Mientras se comprobaba, pudo llegar otra del grupo: `set_key` solo la guarda si gana.
        match self.set_key(&key, 1) {
            Ok(true) => Import::Done,
            _ => Import::Nothing,
        }
    }

    /// La lista que se trajo de utebo/ia la última vez (también de antes de arrancar), si hay.
    pub fn listed_models(&self) -> Option<Vec<Model>> {
        let mut m = self.models.lock().expect("utebo");
        if m.list.is_none() {
            m.list = std::fs::read(self.models_file())
                .ok()
                .and_then(|b| serde_json::from_slice::<Vec<Model>>(&b).ok())
                .filter(|l| !l.is_empty());
        }
        m.list.clone()
    }

    /// La lista que se conoce ([`Utebo::listed_models`]); sin ninguna, el modelo por defecto.
    pub fn known_models(&self) -> Vec<Model> {
        self.listed_models().unwrap_or_else(|| {
            vec![Model {
                id: DEFAULT_MODEL.into(),
                name: DEFAULT_MODEL.into(),
                context: None,
            }]
        })
    }

    /// ¿Es `id` un modelo de utebo/ia (de la lista que se conoce)?
    pub fn is_model(&self, id: &str) -> bool {
        self.known_models().iter().any(|m| m.id == id)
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
            && self.has_key()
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
    /// más vieja, le da la de aquí (con la clave, si hay). Toca el disco: fuera de los hilos de
    /// tokio.
    pub fn answer(&self, msg: KeyMsg) -> KeyMsg {
        let mine = self.version();
        if msg.at > crate::registry::now_ms() + FUTURE_MS {
            return KeyMsg::of(&mine);
        }
        let theirs = msg.version();
        if theirs.newer_than(&mine) {
            if !msg.set {
                return match self.delete_key(msg.at) {
                    Ok(_) => KeyMsg::of(&self.version()),
                    Err(_) => KeyMsg::of(&mine),
                };
            }
            if let Some(key) = msg.key.as_deref().and_then(|k| clean_key(k).ok())
                && self.set_key(&key, msg.at).is_ok()
            {
                return KeyMsg::of(&self.version());
            }
            return KeyMsg {
                need: true,
                ..KeyMsg::of(&mine)
            };
        }
        let mut out = KeyMsg::of(&mine);
        if mine.newer_than(&theirs) && mine.set {
            out.key = self.key();
        }
        out
    }

    /// Lo que se aprende de una respuesta: su versión, si es más nueva. `true` si cambió algo.
    fn adopt(&self, reply: &KeyMsg) -> bool {
        if reply.at > crate::registry::now_ms() + FUTURE_MS
            || !reply.version().newer_than(&self.version())
        {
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

    /// [`Utebo::adopt`], fuera de los hilos de tokio.
    async fn adopt_blocking(self: &Arc<Self>, reply: KeyMsg) -> bool {
        let me = self.clone();
        tokio::task::spawn_blocking(move || me.adopt(&reply))
            .await
            .unwrap_or(false)
    }

    /// Se pone de acuerdo con otro equipo (`call` le manda un mensaje y trae su respuesta):
    /// primero solo la versión; si el otro dice que le falta, la clave. Devuelve si aquí cambió
    /// algo.
    pub async fn sync_with<F, Fut>(self: &Arc<Self>, call: F) -> Result<bool, String>
    where
        F: Fn(KeyMsg) -> Fut,
        Fut: std::future::Future<Output = Result<KeyMsg, String>>,
    {
        let mine = self.version();
        let reply = call(KeyMsg::of(&mine)).await?;
        if reply.need && mine.set {
            if let Some(key) = self.key() {
                let second = call(KeyMsg {
                    key: Some(key),
                    ..KeyMsg::of(&mine)
                })
                .await?;
                return Ok(self.adopt_blocking(second).await);
            }
            return Ok(false);
        }
        Ok(self.adopt_blocking(reply).await)
    }
}

/// Lo que se quita del entorno de una sesión de utebo/ia: lo que haría que Claude Code fuera a
/// otro sitio en vez de a utebo/ia (la clave de la API de Anthropic que tuviera el usuario, que
/// ganaría a la de utebo/ia, como hace `unset` el script; Bedrock, Vertex, Foundry; el token de
/// la cuenta de Claude).
pub const UNSET: [&str; 5] = [
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

/// La orden interna que lanza la de una sesión de utebo/ia con su entorno, tras el perfil de la
/// shell de login: `nido utebo-exec <id> -- <orden>…` (ver `launch::holder_config`).
pub const EXEC_CMD: &str = "utebo-exec";

/// La ventana de contexto con la que arranca una sesión de utebo/ia con `model` (`state`: la
/// carpeta de estado de nido): la que dijo utebo/ia de ese modelo (la última lista conocida); si
/// no, la de por defecto.
pub fn context_for(state: &Path, model: &str) -> u64 {
    std::fs::read(state.join("utebo-models.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<Model>>(&b).ok())
        .and_then(|l| l.into_iter().find(|m| m.id == model))
        .and_then(|m| m.context)
        .unwrap_or_else(|| default_context_from(std::env::var(CONTEXT_ENV).ok()))
}

/// El entorno con el que arranca una sesión de utebo/ia (`None`: no es de utebo/ia), como el
/// script `claude-ia`, con la clave leída ahora de su fichero; sin clave (o si no es de Claude),
/// por qué no arranca. Solo para el entorno del proceso: la clave no va nunca en la orden.
pub fn session_env(
    paths: &crate::launch::Paths,
    session: &crate::registry::Session,
) -> Option<Result<Vec<(String, String)>, &'static str>> {
    let provider = session.provider.as_ref()?;
    let Some(link) = session.claude.as_ref() else {
        return Some(Err(NO_CLAUDE));
    };
    let Some(key) = read_key(&key_file(&paths.state)) else {
        return Some(Err(MISSING_KEY));
    };
    let dir = link
        .config_dir
        .clone()
        .unwrap_or_else(|| config_dir(&paths.home));
    let model = Some(provider.model())
        .filter(|m| valid_model(m))
        .unwrap_or(DEFAULT_MODEL);
    let context = context_for(&paths.state, model);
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
    // Sin `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`: con ella Claude Code desactiva los canales
    // («Channels are not currently available») y la sesión no recibiría los mensajes de nido.
    // Claude Code no conoce estos modelos: sin esto supone 1M y no compacta a tiempo.
    env.push((
        "CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_owned(),
        context.to_string(),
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

/// Las sesiones de utebo/ia que no arrancaron por falta de clave (su guardián lo dejó dicho al
/// salir) y siguen paradas.
pub async fn waiting_for_key(st: &crate::server::AppState) -> Vec<String> {
    let ids: Vec<String> = st
        .registry
        .lock()
        .await
        .sessions()
        .iter()
        .filter(|s| s.provider.is_some())
        .map(|s| s.id.clone())
        .collect();
    ids.into_iter()
        .filter(|id| {
            !crate::launch::is_alive(&st.paths, id)
                && crate::launch::exit_reason(&st.paths, id).as_deref() == Some(MISSING_KEY)
        })
        .collect()
}

/// Con clave nueva en este equipo: el MCP de nido en `~/.claude-ia` (si aún no está, en segundo
/// plano) y otra vez las sesiones de utebo/ia que no arrancaron por falta de clave.
async fn key_arrived(st: Arc<crate::server::AppState>) {
    drop(crate::server::register_utebo_mcp(st.clone()));
    for id in waiting_for_key(&st).await {
        match crate::server::start_session(&st, &id).await {
            Ok(_) => eprintln!("nido: {id}: arrancada con la clave nueva de utebo/ia"),
            Err(e) => eprintln!("nido: {id}: no arrancó con la clave nueva de utebo/ia: {e}"),
        }
    }
}

/// La clave del script `claude-ia`: si aún no se pudo comprobar, se intenta otra vez.
async fn try_import(st: &crate::server::AppState) -> Import {
    let file = st
        .paths
        .home
        .join(".config")
        .join("claude-ia")
        .join("clave");
    let r = st.utebo.import_legacy(&file).await;
    if r == Import::Done {
        eprintln!("nido: importada la clave de utebo/ia del script claude-ia");
    }
    r
}

/// La clave de utebo/ia en todos los equipos del grupo: al arrancar, importa la del script
/// `claude-ia` (una vez, comprobada con utebo/ia; no en un nido de pruebas, con `NIDO_HOME`), y se
/// pone de acuerdo con los demás con cada cambio de aquí (enseguida), al conectar con el hub y
/// cuando entra o sale un equipo del grupo (tras una espera al azar) y cada 5 min. Con clave
/// nueva, lo que la esperaba ([`key_arrived`]).
pub fn spawn(st: Arc<crate::server::AppState>) {
    tokio::spawn(async move {
        let mut import = std::env::var_os("NIDO_HOME").is_none();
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
            let mut changed = false;
            tokio::select! {
                _ = tick.tick() => {}
                r = changes.changed() => {
                    if r.is_err() {
                        return;
                    }
                    // Por si vienen varios juntos.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    changes.borrow_and_update();
                    changed = true;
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
            if import {
                import = try_import(&st).await == Import::Later;
            }
            if st.hub.status.borrow().connected && !st.group.others().is_empty() {
                sync(&st).await;
            }
            if changed && st.utebo.has_key() {
                tokio::spawn(key_arrived(st.clone()));
            }
        }
    });
}

/// La clave guardada en `file`, si la hay.
fn read_key(file: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(file).ok()?;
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
        Utebo::new(dir, url.to_owned())
    }

    /// La versión `(at, set)` (sin la huella).
    fn at_set(u: &Utebo) -> (u64, bool) {
        let v = u.version();
        (v.at, v.set)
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

    /// La clave, en su fichero (0600, fuera de los secretos recordados); su versión aparte y
    /// sin ella. Borrar deja lápida: una clave más vieja ya no entra.
    #[test]
    fn the_key_and_its_version() {
        let tmp = tempfile::tempdir().unwrap();
        let u = utebo(tmp.path(), "http://127.0.0.1:9");
        assert_eq!(u.version(), Version::default());
        assert!(u.key().is_none() && !u.has_key());
        assert!(u.set_key(KEY, 100).unwrap());
        assert_eq!(u.key().as_deref(), Some(KEY));
        assert!(u.has_key());
        assert_eq!(
            u.version(),
            Version {
                at: 100,
                set: true,
                fp: fingerprint(KEY)
            }
        );
        assert_eq!(fingerprint(KEY).len(), 8);
        // La versión (con la huella), junto a la clave; fuera de ahí, nada de ella.
        let version =
            std::fs::read_to_string(tmp.path().join("secrets/utebo/version.json")).unwrap();
        assert!(!version.contains(KEY), "{version}");
        assert!(version.contains(&fingerprint(KEY)), "{version}");
        assert!(!tmp.path().join("utebo.json").exists());
        let file = tmp.path().join("secrets/utebo/clave");
        assert_eq!(key_file(tmp.path()), file);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), KEY);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode();
            assert_eq!(mode(&file) & 0o777, 0o600);
            assert_eq!(mode(file.parent().unwrap()) & 0o777, 0o700);
            assert_eq!(mode(&tmp.path().join("secrets")) & 0o777, 0o700);
        }
        // Ni la herramienta `secret`, ni `nido secrets run`, ni la lista la ven, y olvidar desde
        // la lista no la toca.
        let secrets = crate::secrets::Store::new(tmp.path().join("secrets"));
        assert!(secrets.list(crate::registry::now_ms()).is_empty());
        for name in ["utebo", "clave", "utebo-ia"] {
            assert!(secrets.usable(None, name, 1).is_err(), "{name}");
            assert!(!secrets.forget(name).unwrap_or(false), "{name}");
        }
        assert_eq!(u.key().as_deref(), Some(KEY));
        // Más vieja: no.
        assert!(!u.set_key("sk-utebo-vieja", 50).unwrap());
        assert_eq!(u.key().as_deref(), Some(KEY));
        assert!(u.delete_key(200).unwrap());
        assert!(u.key().is_none() && !u.has_key());
        assert!(!file.exists());
        assert_eq!(at_set(&u), (200, false));
        assert!(!u.set_key(KEY, 150).unwrap());
        assert!(u.key().is_none());
        assert!(u.set_key(KEY, 400).unwrap());
        assert_eq!(u.key().as_deref(), Some(KEY));
    }

    /// Dos versiones con la misma hora: un borrado gana a una clave, y de dos claves, la de huella
    /// mayor (así dos equipos que la cambian a la vez acaban con la misma).
    #[test]
    fn ties_are_broken_the_same_everywhere() {
        let (a, b) = ("sk-utebo-aaaa", "sk-utebo-bbbb");
        let (lo, hi) = if fingerprint(a) < fingerprint(b) {
            (a, b)
        } else {
            (b, a)
        };
        let tmp = tempfile::tempdir().unwrap();
        let u = utebo(tmp.path(), "http://127.0.0.1:9");
        assert!(u.set_key(lo, 7).unwrap());
        assert!(!u.set_key(lo, 7).unwrap());
        assert!(u.set_key(hi, 7).unwrap());
        assert!(!u.set_key(lo, 7).unwrap());
        assert_eq!(u.key().as_deref(), Some(hi));
        assert!(u.delete_key(7).unwrap());
        assert!(!u.set_key(hi, 7).unwrap());
        assert!(!u.delete_key(7).unwrap());
    }

    fn write_script_key(file: &std::path::Path, text: &str) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    /// `~/.config/claude-ia/clave` entra una vez, si este equipo no sabía nada de la clave y
    /// utebo/ia la acepta, con la versión más vieja (1), aunque el fichero sea de ahora: lo que
    /// haya en el grupo, también un borrado, le gana.
    #[tokio::test]
    async fn the_script_key_is_imported_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (url, hits) = fake_models(the_list()).await;
        let file = tmp.path().join("config/claude-ia/clave");
        let u = Arc::new(utebo(&tmp.path().join("a"), &url));
        // Sin fichero, o con uno que no es una clave: nada, sin preguntar.
        assert_eq!(u.import_legacy(&file).await, Import::Nothing);
        write_script_key(&file, "otra cosa\n");
        assert_eq!(u.import_legacy(&file).await, Import::Nothing);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        // Una que utebo/ia no acepta: tampoco.
        write_script_key(&file, "sk-utebo-que-no-vale\n");
        assert_eq!(u.import_legacy(&file).await, Import::Nothing);
        assert!(u.key().is_none());
        // Sin poder comprobarla: más tarde.
        let offline = utebo(&tmp.path().join("b"), "http://127.0.0.1:9");
        write_script_key(&file, &format!("{KEY}\n"));
        assert_eq!(offline.import_legacy(&file).await, Import::Later);
        assert!(offline.key().is_none());
        assert_eq!(at_set(&offline), (0, false));
        // Reciente y buena: entra, con la versión 1.
        assert_eq!(u.import_legacy(&file).await, Import::Done);
        assert_eq!(u.key().as_deref(), Some(KEY));
        assert_eq!(at_set(&u), (1, true));
        // Una vez.
        assert_eq!(u.import_legacy(&file).await, Import::Nothing);
        // Cualquier cosa del grupo le gana, también un borrado de hace mucho.
        let group = Arc::new(utebo(&tmp.path().join("c"), &url));
        group.delete_key(5).unwrap();
        let to = |g: Arc<Utebo>| {
            move |m: KeyMsg| {
                let g = g.clone();
                async move { Ok::<_, String>(g.answer(m)) }
            }
        };
        assert!(u.sync_with(to(group.clone())).await.unwrap());
        assert!(u.key().is_none());
        assert_eq!(at_set(&u), (5, false));
        assert!(group.key().is_none());
        // Con lápida aquí, el fichero ya no entra.
        assert_eq!(u.import_legacy(&file).await, Import::Nothing);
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
        assert_eq!(at_set(&b), (100, true));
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
        assert_eq!(at_set(&b), (300, false));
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
            ..Default::default()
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
            ..Default::default()
        };
        assert!(!format!("{m:?}").contains(KEY));
    }
}
