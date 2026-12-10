//! Canal cifrado de extremo a extremo entre nido y sus teléfonos (Noise), igual por la LAN
//! (`/api/v1/e2e`) que a través del hub. Protocolo: `docs/plans/2026-10-23-hub-design.md`.
//!
//! - **Identidad:** el par de claves X25519 de `<config>/hub.key`. Es lo que los teléfonos
//!   emparejados reconocen: si cambia, hay que volver a emparejarlos. Nunca se regenera solo.
//! - **Emparejar:** un QR con la clave pública, las direcciones y un secreto de un solo uso
//!   (`Noise_IKpsk1`). El teléfono queda apuntado con su clave pública y un token propio.
//! - **Conectar:** `Noise_IK`; el teléfono tiene que estar apuntado. Dentro van flujos, cada uno
//!   una conexión TCP al servidor HTTP de nido: la API de siempre, con el token del teléfono.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

pub const PAIR: &str = "Noise_IKpsk1_25519_ChaChaPoly_SHA256";
pub const CONNECT: &str = "Noise_IK_25519_ChaChaPoly_SHA256";
pub const PROLOGUE: &[u8] = b"nido-e2e-v1";
/// Los mismos con AES-GCM, para el navegador (WebCrypto no tiene ChaCha20-Poly1305).
pub const PAIR_WEB: &str = "Noise_IKpsk1_25519_AESGCM_SHA256";
pub const CONNECT_WEB: &str = "Noise_IK_25519_AESGCM_SHA256";
pub const MODE_PAIR: u8 = 1;
pub const MODE_CONNECT: u8 = 2;
pub const MODE_PAIR_WEB: u8 = 3;
pub const MODE_CONNECT_WEB: u8 = 4;
/// De nido a nido: unirse al grupo con el código de invitación (IKpsk1) y sincronizar entre
/// miembros (IK).
pub const MODE_GROUP_JOIN: u8 = 5;
pub const MODE_GROUP_SYNC: u8 = 6;
/// De nido a nido, entre miembros del grupo (IK): una petición del MCP a las sesiones de otro
/// equipo (`{"method": …, "params": …}`) y su respuesta (`{"ok": …}` o `{"error": "…"}`).
pub const MODE_PEER: u8 = 7;

/// Tramas del túnel: `[tipo][flujo u32 BE][datos]`.
pub const FRAME_OPEN: u8 = 1;
pub const FRAME_DATA: u8 = 2;
pub const FRAME_CLOSE: u8 = 3;
/// El mensaje Noise más largo.
pub const MAX_MSG: usize = 65535;
/// Lo que añade Noise a la respuesta del emparejamiento o la conexión (la clave efímera y la
/// etiqueta del cifrado), con holgura.
const MSG2_OVERHEAD: usize = 128;
/// Lo que cabe en un mensaje Noise menos la etiqueta (16) y la cabecera de la trama (5).
pub const MAX_CHUNK: usize = MAX_MSG - 16 - 5;
/// Lo que cabe en la respuesta de `MODE_PEER`: el segundo mensaje del IK lleva la clave efímera
/// (32) y la etiqueta (16).
pub const PEER_ROOM: usize = MAX_MSG - 32 - 16;
/// Lo que sale cuando el otro equipo no contesta a `MODE_PEER`: no hay hub, no está conectado o
/// tiene una versión de nido que no conoce el modo (y no contesta).
pub const NO_PEER: &str = "sin conexión o versión antigua";
const TOO_LARGE: &str = "la respuesta es demasiado grande";
/// Una petición de `MODE_PEER` vale si su hora (la del que pide) no se aleja más de esto de la de
/// aquí: el hub podría guardarla y repetirla.
const PEER_SKEW_MS: u64 = 60_000;
/// Cuánto se recuerda una petición ya atendida (por su clave efímera), para no atenderla dos
/// veces: lo que puede valer por su hora, con margen.
const PEER_REPLAY: Duration = Duration::from_secs(120);
const REPLAYED: &str = "petición caducada o repetida";

/// Lo que contesta `MODE_PEER`: la respuesta de la herramienta o el error, con el estado HTTP que
/// tendría en la API local.
pub type PeerResult = Result<serde_json::Value, (u16, String)>;

/// Las peticiones de `MODE_PEER` atendidas en los últimos `PEER_REPLAY`, por la clave efímera del
/// que pide (los 32 primeros bytes del primer mensaje). El hub no es de fiar: podría repetir un
/// primer mensaje que vio pasar, y cada repetición volvería a mandar, abrir, contestar o cerrar.
/// Solo en memoria: tras reiniciar no se sabe qué se atendió, así que no vale nada pedido antes de
/// arrancar (`started_ms`).
pub struct PeerReplays {
    seen: Mutex<HashMap<Vec<u8>, Instant>>,
    /// Cuándo se creó (ms): al arrancar nido.
    pub started_ms: u64,
}

impl Default for PeerReplays {
    fn default() -> Self {
        Self::since(crate::group::now_ms())
    }
}

impl PeerReplays {
    /// Como si se hubiera arrancado en `started_ms`.
    pub fn since(started_ms: u64) -> Self {
        Self {
            seen: Mutex::default(),
            started_ms,
        }
    }

    /// La apunta y dice si es la primera vez que llega. Al apuntar, fuera las ya caducadas.
    pub fn first_time(&self, ephemeral: &[u8], now: Instant) -> bool {
        let mut seen = self.seen.lock().expect("peticiones");
        // Justo en el borde aún se recuerda: la hora de la petición (±`PEER_SKEW_MS`) la deja
        // pasar hasta entonces.
        seen.retain(|_, at| now.saturating_duration_since(*at) <= PEER_REPLAY);
        if seen.contains_key(ephemeral) {
            return false;
        }
        seen.insert(ephemeral.to_vec(), now);
        true
    }

    pub fn len(&self) -> usize {
        self.seen.lock().expect("peticiones").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Lo que vale un QR de emparejar.
const PAIR_LIFE: Duration = Duration::from_secs(600);
/// Si el teléfono no dice nada, se cierra.
const IDLE: Duration = Duration::from_secs(120);

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("aleatorio");
    b
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ---------- Identidad ----------

#[derive(Serialize, Deserialize)]
struct KeyFile {
    /// Clave privada X25519 (Noise), base64: la identidad ante los teléfonos.
    x25519: String,
    /// Semilla Ed25519, base64: la identidad ante el hub. Se añade si falta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ed25519: Option<String>,
}

pub struct Identity {
    private: [u8; 32],
    pub public: [u8; 32],
    /// Con la que se firma el reto del hub.
    pub signing: ed25519_dalek::SigningKey,
}

fn key32(b64: &str, what: &str, path: &Path) -> Result<[u8; 32], String> {
    B64.decode(b64.trim())
        .ok()
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| format!("{}: clave {what} no válida", path.display()))
}

impl Identity {
    /// La de `path`, o una nueva si no existe. Si existe pero no se entiende, error: nunca se
    /// sustituye en silencio (los teléfonos emparejados dejarían de funcionar). Si le falta la
    /// clave del hub, se le añade sin tocar la X25519.
    pub fn load_or_create(path: &Path) -> Result<Self, String> {
        let k = match std::fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str::<KeyFile>(&raw)
                .map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => KeyFile {
                x25519: B64.encode(random::<32>()),
                ed25519: None,
            },
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let private = key32(&k.x25519, "X25519", path)?;
        let seed = match &k.ed25519 {
            Some(e) => key32(e, "Ed25519", path)?,
            None => {
                let seed = random::<32>();
                let file = KeyFile {
                    x25519: k.x25519.clone(),
                    ed25519: Some(B64.encode(seed)),
                };
                crate::sys::write_private_atomic(
                    path,
                    &serde_json::to_vec_pretty(&file).expect("json"),
                )
                .map_err(|e| format!("{}: {e}", path.display()))?;
                seed
            }
        };
        Ok(Self::new(private, seed))
    }

    pub fn new(private: [u8; 32], seed: [u8; 32]) -> Self {
        let public = x25519_public(&private);
        Self {
            private,
            public,
            signing: ed25519_dalek::SigningKey::from_bytes(&seed),
        }
    }
}

/// La pública de una privada X25519.
fn x25519_public(private: &[u8; 32]) -> [u8; 32] {
    x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(*private)).to_bytes()
}

// ---------- Teléfonos emparejados ----------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Phone {
    pub id: String,
    pub name: String,
    /// Clave pública X25519 del teléfono, base64.
    pub key: String,
    /// Token propio del teléfono para la API (lo tiene solo él).
    pub token: String,
    /// Clave para cifrar sus avisos (ChaCha20-Poly1305), base64; se le da al emparejar.
    #[serde(default)]
    pub push_key: String,
    /// Su handle en el hub para los avisos (secreto entre el teléfono y nido), si lo tiene.
    #[serde(default)]
    pub handle: Option<String>,
    pub added: u64,
    /// Los `kid` de las claves activas del tablero que se le dieron aquí la última vez
    /// (`GET /api/v1/board/keys`). Si lo quitan en otro equipo, `apply_group` rota la clave
    /// actual si está entre estas: pudo llevársela después de su baja (ver `api_board_keys`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub board_kids: Vec<String>,
    /// Hasta dónde llega con su token: a todo (un teléfono, la web) o solo a la extensión de
    /// navegador (`/api/v1/browser`, ver `browser.rs`).
    #[serde(default, skip_serializing_if = "Scope::is_full")]
    pub scope: Scope,
}

/// El alcance de un dispositivo emparejado. Lo fija nido según el emparejamiento que se abrió
/// (`nido pair` o `nido browser pair`), nunca el dispositivo.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Toda la API (un teléfono, la web de nido).
    #[default]
    Full,
    /// Solo `/api/v1/browser`: la extensión de navegador.
    Browser,
}

impl Scope {
    pub fn is_full(&self) -> bool {
        *self == Scope::Full
    }
}

/// Lo que se puede enseñar de un teléfono (sin claves ni token).
#[derive(Debug, Clone, Serialize)]
pub struct PhoneView {
    pub id: String,
    pub name: String,
    pub added: u64,
    pub push: bool,
    /// `full` (teléfono o web) o `browser` (la extensión de navegador).
    pub scope: Scope,
}

/// Los dispositivos emparejados: los teléfonos (y la web) en `phones.json` y los navegadores
/// (`Scope::Browser`) aparte, en `browsers.json`, al lado. Así un nido de antes, que no sabe de
/// alcances, no ve los navegadores (con él tendrían acceso total): simplemente no entran.
pub struct Phones {
    path: PathBuf,
    browsers_path: PathBuf,
    list: Vec<Phone>,
}

impl Phones {
    pub fn load(path: PathBuf) -> Self {
        let browsers_path = path.with_file_name("browsers.json");
        // Entrada a entrada: una que no se entienda no se lleva las demás.
        let read = |p: &Path| -> Vec<Phone> {
            let what = p.file_name().unwrap_or_default().to_string_lossy();
            std::fs::read_to_string(p)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .map(|v| crate::group::lenient_vec(&what, v))
                .unwrap_or_default()
        };
        let mut list = read(&path);
        // De cuando iban en `phones.json`: se pasan a `browsers.json`.
        let mut migrate = list.iter().any(|p| !p.scope.is_full());
        let browsers: Vec<Phone> = read(&browsers_path)
            .into_iter()
            .map(|mut b| {
                b.scope = Scope::Browser;
                b
            })
            .collect();
        // La misma clave (o el mismo id) en los dos: vale la de `browsers.json` (la de menos
        // acceso). Un nido de antes pudo emparejarla otra vez como teléfono.
        let before = list.len();
        list.retain(|p| !browsers.iter().any(|b| b.key == p.key || b.id == p.id));
        migrate |= list.len() != before;
        list.extend(browsers);
        let me = Self {
            path,
            browsers_path,
            list,
        };
        if migrate && let Err(e) = me.save() {
            eprintln!("nido: no se pudieron pasar los navegadores a browsers.json: {e}");
        }
        me
    }

    fn save(&self) -> std::io::Result<()> {
        // Lleva los tokens: 0600, entero o nada, y en el disco (`board_kids` tiene que
        // sobrevivir a un reinicio). Primero los navegadores: si se corta a medias al pasarlos
        // de `phones.json`, no se pierden.
        let (browsers, phones): (Vec<&Phone>, Vec<&Phone>) =
            self.list.iter().partition(|p| !p.scope.is_full());
        if !browsers.is_empty() || self.browsers_path.exists() {
            crate::sys::write_private_atomic(
                &self.browsers_path,
                &serde_json::to_vec_pretty(&browsers)?,
            )?;
        }
        crate::sys::write_private_atomic(&self.path, &serde_json::to_vec_pretty(&phones)?)
    }

    pub fn views(&self) -> Vec<PhoneView> {
        self.list
            .iter()
            .map(|p| PhoneView {
                id: p.id.clone(),
                name: p.name.clone(),
                added: p.added,
                push: p.handle.is_some(),
                scope: p.scope,
            })
            .collect()
    }

    pub fn list(&self) -> &[Phone] {
        &self.list
    }

    pub fn by_key(&self, key: &[u8]) -> Option<&Phone> {
        let k = B64.encode(key);
        self.list.iter().find(|p| p.key == k)
    }

    /// ¿Es el token de algún teléfono? (comparación en tiempo constante, como la del principal)
    pub fn token_ok(&self, given: &str) -> bool {
        self.list
            .iter()
            .any(|p| crate::auth::ct_eq(given, &p.token))
    }

    /// El dispositivo de ese token (comparación en tiempo constante).
    pub fn by_token(&self, given: &str) -> Option<&Phone> {
        self.list
            .iter()
            .find(|p| crate::auth::ct_eq(given, &p.token))
    }

    /// El id del dispositivo de ese token (para que se dé de baja él mismo).
    pub fn id_by_token(&self, given: &str) -> Option<String> {
        self.by_token(given).map(|p| p.id.clone())
    }

    /// Apunta un teléfono (o lo renueva, si ya estaba con esa clave). Devuelve su token y su
    /// clave de avisos.
    pub fn add(
        &mut self,
        key: &[u8],
        name: &str,
        handle: Option<String>,
    ) -> std::io::Result<Phone> {
        self.add_scoped(key, name, handle, Scope::Full)
    }

    /// Como `add`, con su alcance.
    pub fn add_scoped(
        &mut self,
        key: &[u8],
        name: &str,
        handle: Option<String>,
        scope: Scope,
    ) -> std::io::Result<Phone> {
        let k = B64.encode(key);
        // Al renovarlo, lo que se le dio del llavero sigue en sus manos (un navegador no tiene).
        let board_kids = self
            .list
            .iter()
            .find(|p| p.key == k && p.scope.is_full() && scope.is_full())
            .map(|p| p.board_kids.clone())
            .unwrap_or_default();
        self.list.retain(|p| p.key != k);
        let phone = Phone {
            id: hex(&random::<6>()),
            name: clean_name(name),
            key: k,
            token: hex(&random::<32>()),
            push_key: B64.encode(random::<32>()),
            handle,
            added: unix_now(),
            board_kids,
            scope,
        };
        self.list.push(phone.clone());
        self.save()?;
        Ok(phone)
    }

    /// Para las pruebas: el dispositivo `id` se emparejó en `added` (segundos). Un dispositivo
    /// recién emparejado no puede aprobar un secreto de navegador.
    #[doc(hidden)]
    pub fn backdate(&mut self, id: &str, added: u64) -> std::io::Result<bool> {
        let Some(p) = self.list.iter_mut().find(|p| p.id == id) else {
            return Ok(false);
        };
        p.added = added;
        self.save()?;
        Ok(true)
    }

    /// Apunta qué claves activas del tablero se le dan (`board_kids`), y lo guarda si cambió.
    /// Se junta con lo que ya tenía: dos peticiones a la vez con una rotación entre medias
    /// podrían apuntar la vieja después de la nueva. Solo se quita lo que está en `dead` (las
    /// retiradas o borradas, según una lectura del llavero hecha antes): una retirada no vuelve
    /// a ser la actual. Lo dado ahora se queda siempre. `Ok(false)` si ya no está (lo acaban de
    /// quitar). Si no se puede guardar, queda como estaba, para volver a intentarlo en la
    /// siguiente petición.
    pub fn note_board_kids(
        &mut self,
        id: &str,
        given: Vec<String>,
        dead: &[String],
    ) -> std::io::Result<bool> {
        let Some(i) = self.list.iter().position(|p| p.id == id) else {
            return Ok(false);
        };
        let mut kids: Vec<String> = self.list[i]
            .board_kids
            .iter()
            .filter(|k| !dead.contains(k))
            .cloned()
            .chain(given)
            .collect();
        kids.sort();
        kids.dedup();
        if self.list[i].board_kids == kids {
            return Ok(true);
        }
        let before = std::mem::replace(&mut self.list[i].board_kids, kids);
        if let Err(e) = self.save() {
            self.list[i].board_kids = before;
            return Err(e);
        }
        Ok(true)
    }

    /// El teléfono avisa de su handle en el hub al conectar (por si cambió).
    pub fn set_handle(&mut self, id: &str, handle: Option<String>) -> std::io::Result<()> {
        let Some(p) = self.list.iter_mut().find(|p| p.id == id) else {
            return Ok(());
        };
        if p.handle != handle {
            p.handle = handle;
            self.save()?;
        }
        Ok(())
    }

    /// El hub dice que ese teléfono ya no existe para APNs: sin avisos hasta que se vuelva a
    /// apuntar.
    pub fn forget_handle(&mut self, handle: &str) -> std::io::Result<()> {
        let mut changed = false;
        for p in self
            .list
            .iter_mut()
            .filter(|p| p.handle.as_deref() == Some(handle))
        {
            p.handle = None;
            changed = true;
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    /// Le cambia el nombre. `Ok(false)` si no está.
    pub fn rename(&mut self, id: &str, name: &str) -> std::io::Result<bool> {
        let Some(p) = self.list.iter_mut().find(|p| p.id == id) else {
            return Ok(false);
        };
        let name = clean_name(name);
        if p.name != name {
            p.name = name;
            self.save()?;
        }
        Ok(true)
    }

    pub fn remove_by_key(&mut self, key_b64: &str) -> std::io::Result<bool> {
        let before = self.list.len();
        self.list.retain(|p| p.key != key_b64);
        let removed = self.list.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    pub fn remove(&mut self, id: &str) -> std::io::Result<bool> {
        let before = self.list.len();
        self.list.retain(|p| p.id != id);
        let removed = self.list.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }
}

fn clean_name(n: &str) -> String {
    let n: String = n.chars().filter(|c| !c.is_control()).take(60).collect();
    let n = n.trim();
    if n.is_empty() {
        "teléfono".into()
    } else {
        n.into()
    }
}

// ---------- Emparejar ----------

struct Pending {
    psk: [u8; 32],
    expires: Instant,
}

/// El emparejamiento de una extensión de navegador (`nido browser pair`), aparte del de los
/// teléfonos: los dos pueden estar abiertos a la vez. Lo emparejado con él queda con alcance
/// `Scope::Browser`, y con este nombre si se dio.
struct BrowserPending {
    psk: [u8; 32],
    expires: Instant,
    name: Option<String>,
}

/// Lo que da un secreto de emparejar al gastarse: el alcance y, si se fijó, el nombre.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Grant {
    scope: Scope,
    name: Option<String>,
}

/// Un código que vale varias veces y durante días (para una demostración: p. ej. la revisión
/// de una tienda de apps). Se guarda en disco para que sobreviva a los reinicios.
#[derive(Clone, Serialize, serde::Deserialize)]
struct Standing {
    #[serde(with = "b64_32")]
    psk: [u8; 32],
    /// Segundos Unix en que caduca.
    expires: u64,
}

mod b64_32 {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;

    pub fn serialize<S: serde::Serializer>(v: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&B64URL.encode(v))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let t: String = serde::Deserialize::deserialize(d)?;
        B64URL
            .decode(t)
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| serde::de::Error::custom("clave de 32 bytes"))
    }
}

/// Lo más que dura un código reutilizable.
pub const STANDING_MAX_DAYS: u64 = 90;

/// El QR de emparejar en vigor (solo uno a la vez) y, si se ha pedido, uno reutilizable.
#[derive(Default)]
pub struct Pairing {
    pending: Mutex<Option<Pending>>,
    browser: Mutex<Option<BrowserPending>>,
    standing: Mutex<Option<Standing>>,
    /// Dónde se guarda el reutilizable.
    file: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairOffer {
    pub uri: String,
    /// Segundos Unix en que caduca.
    pub expires: u64,
}

fn pair_uri(
    id: &Identity,
    psk: &[u8; 32],
    expires: u64,
    direct: &[String],
    hub: Option<(&str, &str)>,
) -> String {
    let mut uri = format!(
        "nido://pair?k={}&s={}&x={expires}",
        B64URL.encode(id.public),
        B64URL.encode(psk)
    );
    if !direct.is_empty() {
        uri.push_str(&format!("&u={}", B64URL.encode(direct.join(","))));
    }
    if let Some((h, n)) = hub {
        uri.push_str(&format!("&h={}&n={n}", B64URL.encode(h)));
    }
    uri
}

/// El código de emparejar de una extensión de navegador: el de `pair_uri` y, en `l`, dónde
/// escucha el canal cifrado directo de este nido (un JSON `["ws://<dirección>", …]` en base64url,
/// primero el de este equipo): la extensión prueba antes `ws://<dirección>/api/v1/e2e` y, si no
/// llega, el hub.
fn browser_pair_uri(
    id: &Identity,
    psk: &[u8; 32],
    expires: u64,
    direct: &[String],
    hub: Option<(&str, &str)>,
    local: &[String],
) -> String {
    let mut uri = pair_uri(id, psk, expires, direct, hub);
    if !local.is_empty() {
        let list = serde_json::to_string(local).unwrap_or_default();
        uri.push_str(&format!("&l={}", B64URL.encode(list)));
    }
    uri
}

impl Pairing {
    /// Con el código reutilizable guardado en `file` (si lo hay y no ha caducado).
    pub fn load(file: std::path::PathBuf) -> Self {
        let standing = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Standing>(&b).ok())
            .filter(|s| s.expires > unix_now());
        Self {
            pending: Mutex::new(None),
            browser: Mutex::new(None),
            standing: Mutex::new(standing),
            file: Some(file),
        }
    }

    /// Un QR nuevo (el anterior deja de valer). `direct`: direcciones de nido para el móvil;
    /// `hub`: la del hub y el id de este nido en él, si hay.
    pub fn offer(&self, id: &Identity, direct: &[String], hub: Option<(&str, &str)>) -> PairOffer {
        let psk = random::<32>();
        *self.pending.lock().expect("emparejar") = Some(Pending {
            psk,
            expires: Instant::now() + PAIR_LIFE,
        });
        let expires = unix_now() + PAIR_LIFE.as_secs();
        PairOffer {
            uri: pair_uri(id, &psk, expires, direct, hub),
            expires,
        }
    }

    /// Un código para emparejar una extensión de navegador (`nido browser pair`): el mismo
    /// formato que el de `offer`, una vez y `PAIR_LIFE`, pero lo emparejado con él solo llega a
    /// `/api/v1/browser` (`Scope::Browser`). El anterior de navegador deja de valer; el de los
    /// teléfonos sigue.
    pub fn offer_browser(
        &self,
        id: &Identity,
        direct: &[String],
        hub: Option<(&str, &str)>,
        local: &[String],
        name: Option<String>,
    ) -> PairOffer {
        let psk = random::<32>();
        let name = name.map(|n| clean_name(&n)).filter(|n| !n.is_empty());
        *self.browser.lock().expect("emparejar") = Some(BrowserPending {
            psk,
            expires: Instant::now() + PAIR_LIFE,
            name,
        });
        let expires = unix_now() + PAIR_LIFE.as_secs();
        PairOffer {
            uri: browser_pair_uri(id, &psk, expires, direct, hub, local),
            expires,
        }
    }

    /// Un código que vale para emparejar cualquier número de dispositivos durante `days` días
    /// (sustituye al anterior). Quien lo tenga puede manejar este equipo: solo para demos.
    pub fn offer_standing(
        &self,
        id: &Identity,
        direct: &[String],
        hub: Option<(&str, &str)>,
        days: u64,
    ) -> std::io::Result<PairOffer> {
        let days = days.clamp(1, STANDING_MAX_DAYS);
        let st = Standing {
            psk: random::<32>(),
            expires: unix_now() + days * 86_400,
        };
        if let Some(f) = &self.file {
            if let Some(dir) = f.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = f.with_extension("tmp");
            std::fs::write(
                &tmp,
                serde_json::to_vec(&st).map_err(std::io::Error::other)?,
            )?;
            crate::sys::private_file(&tmp)?;
            std::fs::rename(&tmp, f)?;
        }
        let offer = PairOffer {
            uri: pair_uri(id, &st.psk, st.expires, direct, hub),
            expires: st.expires,
        };
        *self.standing.lock().expect("emparejar") = Some(st);
        Ok(offer)
    }

    /// Retira el código reutilizable (los dispositivos ya emparejados siguen; se quitan aparte).
    pub fn stop_standing(&self) -> std::io::Result<bool> {
        let had = self.standing.lock().expect("emparejar").take().is_some();
        if let Some(f) = &self.file {
            match std::fs::remove_file(f) {
                Ok(()) => return Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(had)
    }

    /// Hasta cuándo vale el reutilizable, si hay.
    pub fn standing_expires(&self) -> Option<u64> {
        self.standing
            .lock()
            .expect("emparejar")
            .as_ref()
            .filter(|s| s.expires > unix_now())
            .map(|s| s.expires)
    }

    /// ¿Hay algún código de emparejar en vigor?
    pub fn is_open(&self) -> bool {
        !self.current().is_empty()
    }

    /// Los secretos que valen ahora: el del QR y el reutilizable.
    fn current(&self) -> Vec<[u8; 32]> {
        let mut out: Vec<[u8; 32]> = self
            .pending
            .lock()
            .expect("emparejar")
            .as_ref()
            .filter(|p| Instant::now() < p.expires)
            .map(|p| p.psk)
            .into_iter()
            .collect();
        out.extend(
            self.browser
                .lock()
                .expect("emparejar")
                .as_ref()
                .filter(|p| Instant::now() < p.expires)
                .map(|p| p.psk),
        );
        out.extend(
            self.standing
                .lock()
                .expect("emparejar")
                .as_ref()
                .filter(|s| s.expires > unix_now())
                .map(|s| s.psk),
        );
        out
    }

    /// Gasta el secreto, si sigue siendo el mismo (solo tras un primer mensaje válido), y dice
    /// qué da. El reutilizable no se gasta.
    fn consume(&self, psk: &[u8; 32]) -> Option<Grant> {
        let full = Grant {
            scope: Scope::Full,
            name: None,
        };
        let mut p = self.pending.lock().expect("emparejar");
        if p.as_ref().is_some_and(|x| &x.psk == psk) {
            *p = None;
            return Some(full);
        }
        drop(p);
        let mut b = self.browser.lock().expect("emparejar");
        if b.as_ref().is_some_and(|x| &x.psk == psk) {
            let name = b.take().and_then(|x| x.name);
            return Some(Grant {
                scope: Scope::Browser,
                name,
            });
        }
        drop(b);
        self.standing
            .lock()
            .expect("emparejar")
            .as_ref()
            .is_some_and(|s| &s.psk == psk && s.expires > unix_now())
            .then_some(full)
    }
}

// ---------- El canal ----------

/// Lo que el canal necesita del gestor.
pub trait Host: Send + Sync + 'static {
    fn identity(&self) -> &Identity;
    fn pairing(&self) -> &Pairing;
    fn phones(&self) -> &Mutex<Phones>;
    /// Dónde abrir los flujos (el servidor HTTP de nido en loopback).
    fn local_addr(&self) -> Option<SocketAddr>;
    /// Dónde abrir los flujos de un navegador (`Scope::Browser`): una escucha aparte, en
    /// loopback, que solo atiende `/api/v1/browser`. Sin ella, sus flujos se cierran.
    fn browser_addr(&self) -> Option<SocketAddr> {
        None
    }
    /// Nombre del equipo, para que el teléfono lo enseñe.
    fn host_name(&self) -> String;
    /// El hub y el id de este nido en él, si está conectado (el teléfono lo apunta al conectar,
    /// por si se emparejó antes de haber hub).
    fn hub_info(&self) -> Option<(String, String)> {
        None
    }
    /// La cuenta de este nido en el hub (`{"name","lang"}`), si el hub la ha dicho: el
    /// dispositivo saca de ella el idioma.
    fn account(&self) -> Option<serde_json::Value> {
        None
    }
    /// El grupo de equipos, si lo hay.
    fn group(&self) -> Option<&crate::group::Group> {
        None
    }
    /// El grupo ha cambiado aquí: hay que contárselo a los demás equipos.
    fn group_changed(&self) {}
    /// Ese dispositivo (su id aquí) ya no está emparejado con ese id: al volver a emparejarse
    /// con la misma clave tiene otro. Lo que haya a nombre del viejo (sus sesiones del hub),
    /// fuera. `old` es la entrada de antes y `now`, el alcance de la nueva (un teléfono que pasa
    /// a navegador deja de ser dispositivo del grupo; un navegador viejo, de baja).
    fn device_replaced(&self, _old: &Phone, _now: Scope) {}
    /// Se acaba de emparejar una extensión de navegador (`Scope::Browser`): se cuenta al grupo.
    fn browser_paired(&self, _phone: &Phone) {}
    /// Se acaba de emparejar un teléfono o una web (`MODE_PAIR`, `MODE_PAIR_WEB`).
    fn device_paired(&self, _phone: &Phone) {}
    /// Un equipo nuevo ha entrado en el grupo con una invitación nuestra.
    fn member_joined(&self, _name: &str) {}
    /// Lo mismo, pero esperando a que se lo hayan contado (al emparejar: el dispositivo recibe la
    /// lista de equipos y puede ir a cualquiera en el momento).
    fn sync_group_now(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
    /// Dónde se apuntan las peticiones de `MODE_PEER` ya atendidas. Sin él, no se atiende
    /// ninguna.
    fn peer_replays(&self) -> Option<&PeerReplays> {
        None
    }
    /// Una petición del MCP desde otro equipo del grupo (`member`, ya comprobado por su clave).
    fn peer_call<'a>(
        &'a self,
        _member: &'a crate::group::Member,
        _method: &'a str,
        _params: serde_json::Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PeerResult> + Send + 'a>> {
        Box::pin(async { Err((501, "este equipo no atiende peticiones de otros".into())) })
    }
}

#[derive(Deserialize)]
struct PairHello {
    #[serde(default)]
    name: String,
    #[serde(default)]
    push: Option<String>,
}

#[derive(Deserialize, Default)]
struct ConnectHello {
    #[serde(default)]
    push: Option<String>,
}

fn builder(pattern: &'static str) -> snow::Builder<'static> {
    snow::Builder::new(pattern.parse().expect("patrón"))
}

/// Atiende una conexión de un teléfono: `rx` trae sus mensajes (WebSocket del propio nido o
/// trama Datos del hub) y `tx` le manda los nuestros. Termina al cerrarse cualquiera de los dos.
pub async fn serve<H: Host>(
    host: std::sync::Arc<H>,
    mut rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<Vec<u8>>,
) {
    let Ok(Some(first)) = tokio::time::timeout(IDLE, rx.recv()).await else {
        return;
    };
    let Some((&mode, msg1)) = first.split_first() else {
        return;
    };
    match mode {
        MODE_PAIR | MODE_PAIR_WEB => {
            let pattern = if mode == MODE_PAIR { PAIR } else { PAIR_WEB };
            pair(&*host, pattern, msg1, &tx).await
        }
        MODE_GROUP_JOIN => group_join(&*host, msg1, &tx).await,
        MODE_GROUP_SYNC => group_sync(&*host, msg1, &tx).await,
        MODE_PEER => peer(&*host, msg1, &tx).await,
        MODE_CONNECT | MODE_CONNECT_WEB => {
            let pattern = if mode == MODE_CONNECT {
                CONNECT
            } else {
                CONNECT_WEB
            };
            if let Some((transport, phone)) = connect(&*host, pattern, msg1, &tx).await {
                tunnel(host, transport, phone, rx, tx).await;
            }
        }
        _ => {}
    }
}

async fn pair<H: Host>(host: &H, pattern: &'static str, msg1: &[u8], tx: &mpsc::Sender<Vec<u8>>) {
    let mut payload = vec![0u8; MAX_MSG];
    // Con psk1 el primer mensaje ya depende del secreto: si no descifra con ninguno de los que
    // valen (el del QR o el reutilizable), no era un código de este nido.
    let found = host.pairing().current().into_iter().find_map(|psk| {
        let mut hs = builder(pattern)
            .local_private_key(&host.identity().private)
            .and_then(|b| b.psk(1, &psk))
            .and_then(|b| b.prologue(PROLOGUE))
            .and_then(|b| b.build_responder())
            .ok()?;
        let n = hs.read_message(msg1, &mut payload).ok()?;
        Some((psk, hs, n))
    });
    let Some((psk, mut hs, n)) = found else {
        return;
    };
    let Some(grant) = host.pairing().consume(&psk) else {
        return;
    };
    let hello: PairHello = serde_json::from_slice(&payload[..n]).unwrap_or(PairHello {
        name: String::new(),
        push: None,
    });
    let Some(key) = hs.get_remote_static().map(<[u8]>::to_vec) else {
        return;
    };
    let browser = grant.scope == Scope::Browser;
    // El nombre que se dio al abrir el emparejamiento manda sobre el que diga el dispositivo.
    let name = match grant.name {
        Some(n) => n,
        None if browser && hello.name.trim().is_empty() => "navegador".to_owned(),
        None => hello.name.clone(),
    };
    // Una extensión de navegador no recibe avisos.
    let handle = hello.push.filter(|h| !browser && valid_handle(h));
    let (added, old) = {
        let mut phones = host.phones().lock().expect("teléfonos");
        let old = phones.by_key(&key).cloned();
        let added = phones.add_scoped(&key, &name, handle, grant.scope);
        (added, old)
    };
    // El id viejo ha salido de la memoria aunque no se haya podido guardar el nuevo.
    if let Some(old) = old.filter(|o| !matches!(&added, Ok(p) if p.id == o.id)) {
        host.device_replaced(&old, grant.scope);
    }
    let phone = match added {
        Ok(p) => p,
        Err(e) => {
            eprintln!("nido: no se pudo apuntar el teléfono: {e}");
            return;
        }
    };
    if browser {
        // Un navegador se queda en este equipo: no entra en los dispositivos del grupo (con los
        // que un teléfono entra por cualquier equipo). Los demás lo usan a través de este.
        eprintln!("nido: navegador emparejado: {}", phone.name);
        host.browser_paired(&phone);
    } else {
        eprintln!("nido: teléfono emparejado: {}", phone.name);
        host.device_paired(&phone);
        if let Some(g) = host.group() {
            g.add_device(&key, &phone.name);
            let _ = tokio::time::timeout(Duration::from_secs(10), host.sync_group_now()).await;
        }
    }
    let mut reply = serde_json::json!({
        "token": phone.token,
        "name": host.host_name(),
    });
    // Un navegador no recibe avisos ni sabe de la cuenta.
    if !browser {
        reply["push_key"] = phone.push_key.into();
    }
    add_group_info(host, &mut reply, browser);
    let mut msg2 = vec![0u8; MAX_MSG];
    if let Ok(n) = hs.write_message(reply.to_string().as_bytes(), &mut msg2) {
        msg2.truncate(n);
        let _ = tx.send(msg2).await;
    }
}

/// El hub, el id de este nido, su cuenta y los equipos del grupo, para el dispositivo. Sin
/// cuenta, no va la clave: el dispositivo se queda con su idioma.
fn add_group_info<H: Host>(host: &H, reply: &mut serde_json::Value, browser: bool) {
    if let Some((hub, id)) = host.hub_info() {
        reply["hub"] = hub.into();
        reply["nido"] = id.into();
    }
    if let Some(g) = host.group() {
        reply["group"] = serde_json::to_value(g.members()).unwrap_or_default();
    }
    // Lo que pone el hub, solo si cabe: si no, no se podría emparejar ni conectar. Va lo
    // último, para medir con todo lo demás ya puesto.
    if let Some(account) = host.account().filter(|_| !browser) {
        reply["account"] = account;
        if reply.to_string().len() + MSG2_OVERHEAD > MAX_MSG
            && let Some(r) = reply.as_object_mut()
        {
            r.remove("account");
        }
    }
}

/// Otro equipo se une al grupo con el código de `nido group invite`.
async fn group_join<H: Host>(host: &H, msg1: &[u8], tx: &mpsc::Sender<Vec<u8>>) {
    let Some(g) = host.group() else { return };
    let Some(secret) = g.current_invite() else {
        return;
    };
    let Ok(mut hs) = builder(PAIR)
        .local_private_key(&host.identity().private)
        .and_then(|b| b.psk(1, &secret))
        .and_then(|b| b.prologue(PROLOGUE))
        .and_then(|b| b.build_responder())
    else {
        return;
    };
    let mut payload = vec![0u8; MAX_MSG];
    let Ok(n) = hs.read_message(msg1, &mut payload) else {
        return;
    };
    if !g.consume_invite(&secret) {
        return;
    }
    #[derive(Deserialize)]
    struct Join {
        id: String,
        name: String,
        state: crate::group::State,
    }
    let Ok(join) = serde_json::from_slice::<Join>(&payload[..n]) else {
        return;
    };
    let Some(key) = hs.get_remote_static().map(|k| B64.encode(k)) else {
        return;
    };
    g.merge(&join.state);
    g.add_member(&join.id, &key, &join.name);
    eprintln!("nido: {} se ha unido al grupo", join.name);
    host.member_joined(&join.name);
    let reply = serde_json::to_vec(&g.snapshot()).unwrap_or_default();
    let mut msg2 = vec![0u8; MAX_MSG];
    if let Ok(n) = hs.write_message(&reply, &mut msg2) {
        msg2.truncate(n);
        let _ = tx.send(msg2).await;
    }
    host.group_changed();
}

/// Otro equipo del grupo nos cuenta su estado; le devolvemos el junto.
async fn group_sync<H: Host>(host: &H, msg1: &[u8], tx: &mpsc::Sender<Vec<u8>>) {
    let Some(g) = host.group() else { return };
    let Ok(mut hs) = builder(CONNECT)
        .local_private_key(&host.identity().private)
        .and_then(|b| b.prologue(PROLOGUE))
        .and_then(|b| b.build_responder())
    else {
        return;
    };
    let mut payload = vec![0u8; MAX_MSG];
    let Ok(n) = hs.read_message(msg1, &mut payload) else {
        return;
    };
    // Solo un miembro del grupo (o uno que acabamos de sacar, para que se entere).
    let Some(key) = hs.get_remote_static().map(|k| B64.encode(k)) else {
        return;
    };
    if g.peer_state(&key).is_none() {
        return;
    }
    let Ok(theirs) = serde_json::from_slice::<crate::group::State>(&payload[..n]) else {
        return;
    };
    // De uno ya quitado no entra nada, y se le contesta sin el llavero (ver `merge_from` y
    // `peer_state`): solo se entera de que está fuera.
    let changed = g.merge_from(&key, &theirs);
    // Si entre medias ha dejado de ser del grupo, ni se le contesta.
    let Some(ours) = g.peer_state(&key) else {
        return;
    };
    let reply = serde_json::to_vec(&ours.into_state()).unwrap_or_default();
    let mut msg2 = vec![0u8; MAX_MSG];
    if let Ok(n) = hs.write_message(&reply, &mut msg2) {
        msg2.truncate(n);
        let _ = tx.send(msg2).await;
    }
    if changed {
        host.group_changed();
    }
}

/// Una petición del MCP de otro equipo del grupo (`MODE_PEER`).
#[derive(Deserialize)]
struct PeerRequest {
    method: String,
    #[serde(default)]
    params: serde_json::Value,
    /// Cuándo se pidió (ms, la hora del que pide). Va cifrado y autenticado con lo demás.
    #[serde(default)]
    at: u64,
}

/// Otro equipo del grupo pide algo a las sesiones de este. Solo un miembro vivo: a los demás (de
/// fuera o ya sacados del grupo) ni se les contesta. Una petición vieja, del futuro o repetida no
/// se atiende (ver `PeerReplays`).
async fn peer<H: Host>(host: &H, msg1: &[u8], tx: &mpsc::Sender<Vec<u8>>) {
    let Some(g) = host.group() else { return };
    let Some(replays) = host.peer_replays() else {
        return;
    };
    let Ok(mut hs) = builder(CONNECT)
        .local_private_key(&host.identity().private)
        .and_then(|b| b.prologue(PROLOGUE))
        .and_then(|b| b.build_responder())
    else {
        return;
    };
    let mut payload = vec![0u8; MAX_MSG];
    let Ok(n) = hs.read_message(msg1, &mut payload) else {
        return;
    };
    let Some(key) = hs.get_remote_static().map(|k| B64.encode(k)) else {
        return;
    };
    let Some(member) = g.snapshot().member_by_key(&key).cloned() else {
        return;
    };
    let result = match serde_json::from_slice::<PeerRequest>(&payload[..n]) {
        Err(e) => Err((400, format!("petición no válida: {e}"))),
        // Vieja, del futuro o de antes de arrancar (lo que se atendió entonces ya no se sabe).
        Ok(r)
            if crate::group::now_ms().abs_diff(r.at) > PEER_SKEW_MS
                || r.at < replays.started_ms =>
        {
            Err((409, REPLAYED.to_owned()))
        }
        // La efímera es lo primero del mensaje (y ya descifró: es de este miembro).
        Ok(_) if !replays.first_time(&msg1[..32], Instant::now()) => {
            Err((409, REPLAYED.to_owned()))
        }
        Ok(r) => host.peer_call(&member, &r.method, r.params).await,
    };
    let mut msg2 = vec![0u8; MAX_MSG];
    if let Ok(n) = hs.write_message(&peer_reply(result), &mut msg2) {
        msg2.truncate(n);
        let _ = tx.send(msg2).await;
    }
}

/// La respuesta de `MODE_PEER`: `{"ok": …}` o `{"error": "…", "code": N}`. Si no cabe en el
/// mensaje, el error de que no cabe (nunca un JSON cortado).
fn peer_reply(result: PeerResult) -> Vec<u8> {
    let v = match result {
        Ok(v) => serde_json::json!({ "ok": v }),
        Err((code, e)) => serde_json::json!({ "error": e, "code": code }),
    };
    match serde_json::to_vec(&v) {
        Ok(b) if b.len() <= PEER_ROOM => b,
        _ => serde_json::json!({ "error": TOO_LARGE, "code": 502 })
            .to_string()
            .into_bytes(),
    }
}

/// Lo que no se entiende de lo que contesta otro equipo.
const BAD_REPLY: &str = "respuesta no válida del otro equipo";

/// Lo que trae la respuesta de `MODE_PEER`. Un error sin código, 502.
fn peer_answer(body: &[u8]) -> PeerResult {
    let bad = || (502, BAD_REPLY.to_owned());
    let mut v: serde_json::Value = serde_json::from_slice(body).map_err(|_| bad())?;
    if let Some(e) = v.get("error") {
        let code = v
            .get("code")
            .and_then(serde_json::Value::as_u64)
            .and_then(|c| u16::try_from(c).ok())
            .filter(|c| (400..600).contains(c))
            .unwrap_or(502);
        return Err(e.as_str().map_or_else(bad, |e| (code, e.to_owned())));
    }
    v.get_mut("ok").map(serde_json::Value::take).ok_or_else(bad)
}

/// Pide `method` al nido de otro equipo del grupo (su clave, `remote`) por `MODE_PEER`, con la
/// hora de ahora. `exchange` lleva el primer mensaje y trae la respuesta (el hub,
/// `Hub::exchange`); si falla, el otro no está o no conoce el modo: `NO_PEER`, con 502.
pub async fn peer_request<F, Fut>(
    id: &Identity,
    remote: &[u8; 32],
    method: &str,
    params: serde_json::Value,
    exchange: F,
) -> PeerResult
where
    F: FnOnce(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, String>>,
{
    let payload = serde_json::json!({
        "method": method, "params": params, "at": crate::group::now_ms()
    })
    .to_string();
    // Con una identidad y una clave válidas, solo falla si no cabe.
    let (dial, first) = Dial::start_mode(id, remote, None, MODE_PEER, payload.as_bytes())
        .map_err(|_| (413, "la petición es demasiado grande".to_owned()))?;
    let reply = exchange(first)
        .await
        .map_err(|_| (502, NO_PEER.to_owned()))?;
    let body = dial
        .finish(&reply)
        .map_err(|_| (502, BAD_REPLY.to_owned()))?;
    peer_answer(&body)
}

/// Lado del que inicia (de nido a otro nido): manda el primer mensaje y lee la respuesta. El
/// transporte lo pone quien llama (el hub).
pub struct Dial {
    hs: snow::HandshakeState,
}

/// Una vuelta de sincronización del grupo: cuenta el estado a cada equipo vivo (por `exchange`,
/// con su id en el hub) y junta lo que conteste. Devuelve si alguno sabía algo nuevo.
///
/// La lista se saca al empezar, pero lo que conteste uno puede sacar del grupo a otro que viene
/// detrás: antes de llamarle y antes de juntar lo suyo se mira otra vez que siga vivo. Si no, se
/// le mandaría el llavero y, al enterarse de la baja por ese mensaje, contestaría dándose de alta
/// de nuevo, por encima de nuestra baja.
pub async fn sync_members<F, Fut>(g: &crate::group::Group, identity: &Identity, exchange: F) -> bool
where
    F: Fn(String, Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, String>>,
{
    let mut learned = false;
    for m in g.others() {
        let Ok(key) = B64.decode(&m.key) else {
            continue;
        };
        let Ok(key) = <[u8; 32]>::try_from(key) else {
            continue;
        };
        let Some(crate::group::PeerState::Live(ours)) = g.peer_state(&m.key) else {
            continue;
        };
        let ours = serde_json::to_vec(&ours).unwrap_or_default();
        let Ok((dial, first)) = Dial::start(identity, &key, None, &ours) else {
            continue;
        };
        let Ok(reply) = exchange(m.id.clone(), first).await else {
            continue; // apagado o sin conexión: ya se pondrá al día
        };
        if let Ok(payload) = dial.finish(&reply)
            && let Ok(theirs) = serde_json::from_slice::<crate::group::State>(&payload)
            && g.merge_from(&m.key, &theirs)
        {
            learned = true;
        }
    }
    learned
}

impl Dial {
    /// `psk`: el secreto del código, al unirse; sin él, sincronizar entre miembros.
    pub fn start(
        id: &Identity,
        remote: &[u8; 32],
        psk: Option<&[u8; 32]>,
        payload: &[u8],
    ) -> Result<(Self, Vec<u8>), String> {
        let mode = if psk.is_some() {
            MODE_GROUP_JOIN
        } else {
            MODE_GROUP_SYNC
        };
        Self::start_mode(id, remote, psk, mode, payload)
    }

    /// Con el modo que se diga: con `psk`, `Noise_IKpsk1`; sin él, `Noise_IK`.
    pub fn start_mode(
        id: &Identity,
        remote: &[u8; 32],
        psk: Option<&[u8; 32]>,
        mode: u8,
        payload: &[u8],
    ) -> Result<(Self, Vec<u8>), String> {
        let mut b = builder(if psk.is_some() { PAIR } else { CONNECT })
            .local_private_key(&id.private)
            .and_then(|b| b.remote_public_key(remote))
            .and_then(|b| b.prologue(PROLOGUE))
            .map_err(|e| e.to_string())?;
        if let Some(p) = psk {
            b = b.psk(1, p).map_err(|e| e.to_string())?;
        }
        let mut hs = b.build_initiator().map_err(|e| e.to_string())?;
        let mut msg = vec![0u8; MAX_MSG];
        let n = hs
            .write_message(payload, &mut msg)
            .map_err(|e| e.to_string())?;
        let mut first = vec![mode];
        first.extend_from_slice(&msg[..n]);
        Ok((Self { hs }, first))
    }

    pub fn finish(mut self, msg2: &[u8]) -> Result<Vec<u8>, String> {
        let mut payload = vec![0u8; MAX_MSG];
        let n = self
            .hs
            .read_message(msg2, &mut payload)
            .map_err(|_| "el otro equipo no aceptó (¿código usado o caducado?)".to_owned())?;
        payload.truncate(n);
        Ok(payload)
    }
}

fn valid_handle(h: &str) -> bool {
    (16..=64).contains(&h.len())
        && h.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn connect<H: Host>(
    host: &H,
    pattern: &'static str,
    msg1: &[u8],
    tx: &mpsc::Sender<Vec<u8>>,
) -> Option<(snow::TransportState, String)> {
    let mut hs = builder(pattern)
        .local_private_key(&host.identity().private)
        .and_then(|b| b.prologue(PROLOGUE))
        .and_then(|b| b.build_responder())
        .ok()?;
    let mut payload = vec![0u8; MAX_MSG];
    let n = hs.read_message(msg1, &mut payload).ok()?;
    let key = hs.get_remote_static()?.to_vec();
    let hello: ConnectHello = serde_json::from_slice(&payload[..n]).unwrap_or_default();
    let known = host
        .phones()
        .lock()
        .expect("teléfonos")
        .by_key(&key)
        .map(|p| (p.id.clone(), p.scope));
    // Una extensión de navegador no recibe avisos: su handle no se apunta.
    let browser = matches!(known, Some((_, Scope::Browser)));
    let known = known.map(|(id, _)| id);
    // Un dispositivo emparejado con otro equipo del grupo: se apunta aquí con su propio token.
    let phone_id = match known {
        Some(id) => id,
        None => {
            let name = host.group().and_then(|g| g.device_name(&key))?;
            let p = host
                .phones()
                .lock()
                .expect("teléfonos")
                .add(&key, &name, None)
                .ok()?;
            eprintln!("nido: {} entra por el grupo", p.name);
            p.id
        }
    };
    if let Err(e) = host.phones().lock().expect("teléfonos").set_handle(
        &phone_id,
        hello.push.filter(|h| !browser && valid_handle(h)),
    ) {
        eprintln!("nido: no se pudo guardar el handle del teléfono: {e}");
    }
    // Su token y su clave de avisos de este equipo, y cómo llegar al resto del grupo.
    let (token, push_key) = host
        .phones()
        .lock()
        .expect("teléfonos")
        .list()
        .iter()
        .find(|p| p.id == phone_id)
        .map(|p| (p.token.clone(), p.push_key.clone()))?;
    let mut reply = serde_json::json!({ "name": host.host_name(), "token": token });
    if !browser {
        reply["push_key"] = push_key.into();
    }
    add_group_info(host, &mut reply, browser);
    let mut msg2 = vec![0u8; MAX_MSG];
    let n = hs
        .write_message(reply.to_string().as_bytes(), &mut msg2)
        .ok()?;
    msg2.truncate(n);
    tx.send(msg2).await.ok()?;
    Some((hs.into_transport_mode().ok()?, phone_id))
}

/// `[tipo][flujo][datos]`
pub fn frame(kind: u8, flow: u32, data: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(5 + data.len());
    f.push(kind);
    f.extend_from_slice(&flow.to_be_bytes());
    f.extend_from_slice(data);
    f
}

pub fn parse_frame(f: &[u8]) -> Option<(u8, u32, &[u8])> {
    if f.len() < 5 {
        return None;
    }
    let flow = u32::from_be_bytes(f[1..5].try_into().ok()?);
    Some((f[0], flow, &f[5..]))
}

/// El túnel: cada flujo es una conexión TCP al servidor HTTP de nido. Una sola tarea tiene el
/// estado de Noise (cifrar y descifrar van en orden); los flujos le pasan lo que leen.
async fn tunnel<H: Host>(
    host: std::sync::Arc<H>,
    mut noise: snow::TransportState,
    phone_id: String,
    mut rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<Vec<u8>>,
) {
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(64);
    let mut flows: HashMap<u32, mpsc::Sender<Vec<u8>>> = HashMap::new();
    let mut plain = vec![0u8; MAX_MSG];
    let mut cipher = vec![0u8; MAX_MSG];
    // Los flujos de un navegador van a su escucha aparte: por ellos no se llega a nada más,
    // mande él lo que mande.
    let browser = host
        .phones()
        .lock()
        .expect("teléfonos")
        .list()
        .iter()
        .any(|p| p.id == phone_id && p.scope == Scope::Browser);
    loop {
        tokio::select! {
            msg = tokio::time::timeout(IDLE, rx.recv()) => {
                let Ok(Some(msg)) = msg else { break };
                // Quitado mientras estaba conectado: fuera.
                if !host.phones().lock().expect("teléfonos").list().iter().any(|p| p.id == phone_id) {
                    break;
                }
                let Ok(n) = noise.read_message(&msg, &mut plain) else { break };
                let Some((kind, flow, data)) = parse_frame(&plain[..n]) else { break };
                match kind {
                    FRAME_OPEN => {
                        let addr = if browser { host.browser_addr() } else { host.local_addr() };
                        let Some(addr) = addr else {
                            let _ = out_tx.send(frame(FRAME_CLOSE, flow, &[])).await;
                            continue;
                        };
                        let (w_tx, w_rx) = mpsc::channel::<Vec<u8>>(32);
                        flows.insert(flow, w_tx);
                        tokio::spawn(run_flow(addr, flow, w_rx, out_tx.clone()));
                    }
                    FRAME_DATA => {
                        if let Some(w) = flows.get(&flow)
                            && w.send(data.to_vec()).await.is_err()
                        {
                            flows.remove(&flow);
                        }
                    }
                    FRAME_CLOSE => {
                        flows.remove(&flow);
                    }
                    _ => break,
                }
            }
            Some(f) = out_rx.recv() => {
                if let Some((FRAME_CLOSE, flow, _)) = parse_frame(&f) {
                    flows.remove(&flow);
                }
                let Ok(n) = noise.write_message(&f, &mut cipher) else { break };
                if tx.send(cipher[..n].to_vec()).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Un flujo: conecta con nido y pasa los datos en los dos sentidos.
async fn run_flow(
    addr: SocketAddr,
    flow: u32,
    mut from_phone: mpsc::Receiver<Vec<u8>>,
    out: mpsc::Sender<Vec<u8>>,
) {
    let Ok(stream) = tokio::net::TcpStream::connect(addr).await else {
        let _ = out.send(frame(FRAME_CLOSE, flow, &[])).await;
        return;
    };
    let _ = stream.set_nodelay(true);
    let (mut rd, mut wr) = stream.into_split();
    let out2 = out.clone();
    let reader = tokio::spawn(async move {
        let mut buf = vec![0u8; MAX_CHUNK];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out2.send(frame(FRAME_DATA, flow, &buf[..n])).await.is_err() {
                        return;
                    }
                }
            }
        }
        let _ = out2.send(frame(FRAME_CLOSE, flow, &[])).await;
    });
    while let Some(data) = from_phone.recv().await {
        if wr.write_all(&data).await.is_err() {
            break;
        }
    }
    // El teléfono cerró su lado: se cierra el nuestro y se espera a que nido termine.
    let _ = wr.shutdown().await;
    let _ = reader.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Lo apuntado se junta con lo de antes (dos peticiones a la vez con una rotación entre
    /// medias no dejan solo la vieja): solo se quita lo que se sabe retirado o borrado.
    #[test]
    fn the_board_kids_add_up_and_only_dead_ones_go() {
        let dir = tempfile::tempdir().unwrap();
        let mut phones = Phones::load(dir.path().join("phones.json"));
        let p = phones.add(&[1u8; 32], "tel", None).unwrap();
        let kids = |v: &[&str]| v.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let noted = |phones: &Phones| phones.list()[0].board_kids.clone();
        phones.note_board_kids(&p.id, kids(&["b"]), &[]).unwrap();
        // La petición vieja apunta después, con la de antes de rotar: quedan las dos.
        phones.note_board_kids(&p.id, kids(&["a"]), &[]).unwrap();
        assert_eq!(noted(&phones), kids(&["a", "b"]));
        phones
            .note_board_kids(&p.id, kids(&["c"]), &kids(&["a", "x"]))
            .unwrap();
        assert_eq!(noted(&phones), kids(&["b", "c"]));
        // Lo dado ahora no se quita aunque salga como retirado (no puede: se da por activo).
        phones
            .note_board_kids(&p.id, kids(&["c"]), &kids(&["b"]))
            .unwrap();
        assert_eq!(noted(&phones), kids(&["c"]));
    }

    /// `phones.json` lleva los tokens: 0600, también si quedó un temporal de antes con otros
    /// permisos (el `write_private` de antes lo abría sin crearlo y conservaba su modo).
    #[cfg(unix)]
    #[test]
    fn the_phones_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phones.json");
        let tmp = dir.path().join("phones.json.tmp");
        std::fs::write(&tmp, b"de antes").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut phones = Phones::load(path.clone());
        phones.add(&[1u8; 32], "tel", None).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!tmp.exists());
    }

    /// Lo que se le dio del llavero se guarda con el teléfono, sobrevive a reemparejarlo, y un
    /// `phones.json` de antes (sin el campo) se lee igual.
    #[test]
    fn the_board_kids_given_to_a_phone_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phones.json");
        let mut phones = Phones::load(path.clone());
        let p = phones.add(&[1u8; 32], "tel", None).unwrap();
        assert!(p.board_kids.is_empty());
        let kids = vec!["00112233aabbccdd".to_owned()];
        assert!(phones.note_board_kids(&p.id, kids.clone(), &[]).unwrap());
        assert!(
            !phones
                .note_board_kids("no-esta", kids.clone(), &[])
                .unwrap()
        );
        assert_eq!(Phones::load(path.clone()).list()[0].board_kids, kids);
        let again = phones.add(&[1u8; 32], "tel", None).unwrap();
        assert_eq!(again.board_kids, kids, "reemparejado, sigue teniéndolas");
        // Un fichero de antes.
        let path = dir.path().join("antes.json");
        let old = serde_json::json!([{"id": "a1", "name": "tel", "key": "k", "token": "t",
            "added": 1}]);
        std::fs::write(&path, old.to_string()).unwrap();
        let phones = Phones::load(path.clone());
        assert_eq!(phones.list().len(), 1);
        assert!(phones.list()[0].board_kids.is_empty());
        // Sin claves dadas, el campo no se escribe.
        let text = serde_json::to_string(&phones.list()[0]).unwrap();
        assert!(!text.contains("board_kids"), "{text}");
    }

    struct TestHost {
        id: Identity,
        pairing: Pairing,
        phones: Mutex<Phones>,
        addr: Option<SocketAddr>,
        group: Option<crate::group::Group>,
        replays: PeerReplays,
        /// Los ids de los dispositivos que se volvieron a emparejar (`device_replaced`).
        replaced: Mutex<Vec<String>>,
        /// La cuenta del hub que se da a los dispositivos.
        account: Mutex<Option<serde_json::Value>>,
        /// Los avisos de dispositivo emparejado y equipo nuevo («dispositivo: <nombre>»,
        /// «equipo: <nombre>»).
        events: Mutex<Vec<String>>,
    }

    impl Host for TestHost {
        fn identity(&self) -> &Identity {
            &self.id
        }
        fn pairing(&self) -> &Pairing {
            &self.pairing
        }
        fn phones(&self) -> &Mutex<Phones> {
            &self.phones
        }
        fn local_addr(&self) -> Option<SocketAddr> {
            self.addr
        }
        fn host_name(&self) -> String {
            "equipo".into()
        }
        fn group(&self) -> Option<&crate::group::Group> {
            self.group.as_ref()
        }
        fn peer_replays(&self) -> Option<&PeerReplays> {
            Some(&self.replays)
        }
        fn device_replaced(&self, old: &super::Phone, _now: Scope) {
            self.replaced.lock().unwrap().push(old.id.clone());
        }
        fn device_paired(&self, phone: &super::Phone) {
            self.events
                .lock()
                .unwrap()
                .push(format!("dispositivo: {}", phone.name));
        }
        fn member_joined(&self, name: &str) {
            self.events.lock().unwrap().push(format!("equipo: {name}"));
        }
        fn account(&self) -> Option<serde_json::Value> {
            self.account.lock().unwrap().clone()
        }
        /// Devuelve quién y qué pidió; `grande`, una respuesta que no cabe; `falla`, un error.
        fn peer_call<'a>(
            &'a self,
            member: &'a crate::group::Member,
            method: &'a str,
            params: serde_json::Value,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PeerResult> + Send + 'a>> {
            Box::pin(async move {
                match method {
                    "grande" => Ok(serde_json::json!("x".repeat(70_000))),
                    "falla" => Err((409, "no se pudo".into())),
                    _ => Ok(serde_json::json!({
                        "member": member.id, "method": method, "params": params
                    })),
                }
            })
        }
    }

    fn test_host(dir: &Path, addr: Option<SocketAddr>) -> Arc<TestHost> {
        Arc::new(TestHost {
            id: Identity::load_or_create(&dir.join("hub.key")).unwrap(),
            pairing: Pairing::default(),
            phones: Mutex::new(Phones::load(dir.join("phones.json"))),
            addr,
            group: None,
            replays: PeerReplays::default(),
            replaced: Default::default(),
            events: Default::default(),
            account: Default::default(),
        })
    }

    /// Un nido con grupo: él, `mac` (miembro vivo) y `viejo` (ya fuera del grupo).
    fn group_host(dir: &Path, mac: &Identity, viejo: &Identity) -> Arc<TestHost> {
        group_host_since(dir, mac, viejo, now())
    }

    /// Lo mismo, arrancado en `started` (ms).
    fn group_host_since(
        dir: &Path,
        mac: &Identity,
        viejo: &Identity,
        started: u64,
    ) -> Arc<TestHost> {
        let id = Identity::load_or_create(&dir.join("hub.key")).unwrap();
        let g = crate::group::Group::load(dir.join("group.json"), id.public);
        g.set_self("yo-id", "equipo");
        g.add_member("mac-id", &B64.encode(mac.public), "Mac");
        g.add_member("viejo-id", &B64.encode(viejo.public), "Viejo");
        assert!(g.remove_member("viejo-id"));
        Arc::new(TestHost {
            id,
            pairing: Pairing::default(),
            phones: Mutex::new(Phones::load(dir.join("phones.json"))),
            addr: None,
            group: Some(g),
            replays: PeerReplays::since(started),
            replaced: Default::default(),
            events: Default::default(),
            account: Default::default(),
        })
    }

    fn new_identity(dir: &Path, name: &str) -> Identity {
        Identity::load_or_create(&dir.join(format!("{name}.key"))).unwrap()
    }

    /// Un ida y vuelta `MODE_PEER` con `host`, sin hub: lo que conteste (`None`: nada).
    async fn exchange_with<H: Host>(host: &Arc<H>, first: Vec<u8>) -> Result<Vec<u8>, String> {
        let (tx, mut rx) = Phone::start(host);
        tx.send(first).await.map_err(|e| e.to_string())?;
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .map_err(|_| "el otro equipo no contesta".to_owned())?
            .ok_or_else(|| "el otro equipo cerró sin contestar".to_owned())
    }

    /// Lo que contesta `host` a `from` (el JSON entero de la respuesta), si contesta.
    async fn ask_peer<H: Host>(
        host: &Arc<H>,
        from: &Identity,
        payload: &[u8],
    ) -> Option<serde_json::Value> {
        let (dial, first) =
            Dial::start_mode(from, &host.identity().public, None, MODE_PEER, payload).unwrap();
        let reply = exchange_with(host, first).await.ok()?;
        let body = dial.finish(&reply).expect("descifra");
        Some(serde_json::from_slice(&body).expect("JSON válido"))
    }

    /// Un teléfono de pruebas: su clave y un canal con nido.
    struct Phone {
        kp: snow::Keypair,
    }

    impl Phone {
        fn new() -> Self {
            Self {
                kp: builder(CONNECT).generate_keypair().unwrap(),
            }
        }

        fn start<H: Host>(host: &Arc<H>) -> (mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>) {
            let (to_nido, nido_rx) = mpsc::channel(64);
            let (nido_tx, from_nido) = mpsc::channel(64);
            tokio::spawn(serve(host.clone(), nido_rx, nido_tx));
            (to_nido, from_nido)
        }

        async fn pair<H: Host>(
            &self,
            host: &Arc<H>,
            server_key: &[u8],
            psk: &[u8; 32],
        ) -> Option<serde_json::Value> {
            let (tx, mut rx) = Self::start(host);
            let mut hs = builder(PAIR)
                .local_private_key(&self.kp.private)
                .unwrap()
                .remote_public_key(server_key)
                .unwrap()
                .psk(1, psk)
                .unwrap()
                .prologue(PROLOGUE)
                .unwrap()
                .build_initiator()
                .unwrap();
            let mut m = vec![0u8; 65535];
            let n = hs
                .write_message(
                    br#"{"name":"iPhone de prueba","push":"hhhhhhhhhhhhhhhhhhhhhh"}"#,
                    &mut m,
                )
                .unwrap();
            let mut first = vec![MODE_PAIR];
            first.extend_from_slice(&m[..n]);
            tx.send(first).await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .ok()??;
            let mut p = vec![0u8; 65535];
            let n = hs.read_message(&reply, &mut p).ok()?;
            serde_json::from_slice(&p[..n]).ok()
        }

        async fn connect<H: Host>(
            &self,
            host: &Arc<H>,
            server_key: &[u8],
        ) -> Option<(
            snow::TransportState,
            mpsc::Sender<Vec<u8>>,
            mpsc::Receiver<Vec<u8>>,
        )> {
            let (noise, tx, rx, _) = self.connect_info(host, server_key).await?;
            Some((noise, tx, rx))
        }

        /// Lo mismo, y la información de conexión que da nido.
        async fn connect_info<H: Host>(
            &self,
            host: &Arc<H>,
            server_key: &[u8],
        ) -> Option<(
            snow::TransportState,
            mpsc::Sender<Vec<u8>>,
            mpsc::Receiver<Vec<u8>>,
            serde_json::Value,
        )> {
            let (tx, mut rx) = Self::start(host);
            let mut hs = builder(CONNECT)
                .local_private_key(&self.kp.private)
                .unwrap()
                .remote_public_key(server_key)
                .unwrap()
                .prologue(PROLOGUE)
                .unwrap()
                .build_initiator()
                .unwrap();
            let mut m = vec![0u8; 65535];
            let n = hs.write_message(b"{}", &mut m).unwrap();
            let mut first = vec![MODE_CONNECT];
            first.extend_from_slice(&m[..n]);
            tx.send(first).await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .ok()??;
            let mut p = vec![0u8; 65535];
            let n = hs.read_message(&reply, &mut p).ok()?;
            let info = serde_json::from_slice(&p[..n]).ok()?;
            Some((hs.into_transport_mode().unwrap(), tx, rx, info))
        }
    }

    fn psk_of(uri: &str) -> [u8; 32] {
        let s = uri
            .split(['?', '&'])
            .find_map(|kv| kv.strip_prefix("s="))
            .unwrap();
        B64URL.decode(s).unwrap().try_into().unwrap()
    }

    /// El emparejamiento de un navegador va aparte del de los teléfonos y da alcance «browser»
    /// (con su nombre); su código lleva dónde escucha nido en `l`, un JSON en base64url.
    #[test]
    fn a_browser_pairing_grants_the_browser_scope() {
        let id = Identity::new([1; 32], [2; 32]);
        let p = Pairing::default();
        let phone = p.offer(&id, &[], None);
        let local = vec!["ws://127.0.0.1:7691".to_owned()];
        let browser = p.offer_browser(
            &id,
            &[],
            Some(("wss://hub.invalid", "nido-1")),
            &local,
            Some(" Chrome\u{7} casa ".into()),
        );
        let l = browser
            .uri
            .split(['?', '&'])
            .find_map(|kv| kv.strip_prefix("l="))
            .unwrap();
        let l: Vec<String> = serde_json::from_slice(&B64URL.decode(l).unwrap()).unwrap();
        assert_eq!(l, local);
        assert!(browser.uri.starts_with("nido://pair?k="));
        assert!(browser.uri.contains("&h=") && browser.uri.contains("&n=nido-1"));
        assert!(!phone.uri.contains("&l="));
        // Los dos valen a la vez, cada uno con lo suyo, y una sola vez.
        assert_eq!(p.current().len(), 2);
        let g = p.consume(&psk_of(&browser.uri)).unwrap();
        assert_eq!(g.scope, Scope::Browser);
        assert_eq!(g.name.as_deref(), Some("Chrome casa"));
        assert_eq!(p.consume(&psk_of(&browser.uri)), None);
        let g = p.consume(&psk_of(&phone.uri)).unwrap();
        assert_eq!(g.scope, Scope::Full);
        assert!(p.current().is_empty());
    }

    #[test]
    fn identity_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let a = Identity::load_or_create(&dir.path().join("hub.key")).unwrap();
        let b = Identity::load_or_create(&dir.path().join("hub.key")).unwrap();
        assert_eq!(a.public, b.public);
        std::fs::write(dir.path().join("hub.key"), "basura").unwrap();
        assert!(
            Identity::load_or_create(&dir.path().join("hub.key")).is_err(),
            "nunca se sustituye"
        );
    }

    #[tokio::test]
    async fn standing_code_pairs_many_survives_restart_and_stops() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pair-demo.json");
        let host = Arc::new(TestHost {
            id: Identity::load_or_create(&dir.path().join("hub.key")).unwrap(),
            pairing: Pairing::load(file.clone()),
            phones: Mutex::new(Phones::load(dir.path().join("phones.json"))),
            addr: None,
            group: None,
            replays: PeerReplays::default(),
            replaced: Default::default(),
            events: Default::default(),
            account: Default::default(),
        });
        let server_key = host.id.public.to_vec();
        let offer = host
            .pairing
            .offer_standing(&host.id, &[], None, 30)
            .unwrap();
        let psk = psk_of(&offer.uri);
        assert!(offer.expires > unix_now() + 29 * 86_400);
        // Vale para varios, y no estorba al QR de una vez.
        assert!(Phone::new().pair(&host, &server_key, &psk).await.is_some());
        let qr = psk_of(&host.pairing.offer(&host.id, &[], None).uri);
        assert!(Phone::new().pair(&host, &server_key, &psk).await.is_some());
        assert!(Phone::new().pair(&host, &server_key, &qr).await.is_some());

        // Tras reiniciar sigue valiendo (está en disco, solo para el usuario).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let again = Pairing::load(file.clone());
        assert_eq!(again.standing_expires(), Some(offer.expires));

        // Retirado, ya no empareja.
        assert!(host.pairing.stop_standing().unwrap());
        assert!(!file.exists());
        assert!(Phone::new().pair(&host, &server_key, &psk).await.is_none());
        assert_eq!(host.phones.lock().unwrap().views().len(), 3);
    }

    /// El mismo dispositivo, emparejado otra vez: tiene otro id, y el viejo se da por quitado (lo
    /// que haya a su nombre, como sus sesiones del hub, ya no se podría quitar).
    /// Un navegador emparejado no recibe la clave de avisos ni la cuenta; y si un teléfono se
    /// vuelve a emparejar como navegador (misma clave), se avisa con su alcance de antes.
    #[tokio::test]
    async fn a_browser_gets_no_push_key_nor_account() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path(), None);
        *host.account.lock().unwrap() = Some(serde_json::json!({"id": "cuenta"}));
        let server_key = host.id.public.to_vec();
        let phone = Phone::new();
        let psk = psk_of(&host.pairing.offer(&host.id, &[], None).uri);
        let r = phone.pair(&host, &server_key, &psk).await.unwrap();
        assert!(r["push_key"].is_string() && r["account"].is_object(), "{r}");
        let offer = host.pairing.offer_browser(&host.id, &[], None, &[], None);
        let r = phone
            .pair(&host, &server_key, &psk_of(&offer.uri))
            .await
            .unwrap();
        assert!(r["token"].is_string(), "{r}");
        assert!(
            r.get("push_key").is_none() && r.get("account").is_none(),
            "{r}"
        );
        let list = host.phones.lock().unwrap().list().to_vec();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].scope, Scope::Browser);
        assert_eq!(host.replaced.lock().unwrap().len(), 1);
        // Y al conectar, tampoco.
        let (_, _, _, info) = phone.connect_info(&host, &server_key).await.unwrap();
        assert!(
            info.get("push_key").is_none() && info.get("account").is_none(),
            "{info}"
        );
    }

    /// Los navegadores van en `browsers.json`, no en `phones.json` (un nido de antes los vería
    /// como teléfonos con acceso total); los que estuvieran en `phones.json` se pasan al cargar.
    #[test]
    fn browsers_live_in_their_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phones.json");
        let mut phones = Phones::load(path.clone());
        phones.add(&[1u8; 32], "tel", None).unwrap();
        let b = phones
            .add_scoped(&[2u8; 32], "chrome", None, Scope::Browser)
            .unwrap();
        let read = |name: &str| -> Vec<serde_json::Value> {
            serde_json::from_slice(&std::fs::read(dir.path().join(name)).unwrap()).unwrap()
        };
        assert_eq!(read("phones.json").len(), 1);
        assert_eq!(read("browsers.json")[0]["id"], b.id.as_str());
        let again = Phones::load(path.clone());
        assert_eq!(again.list().len(), 2);
        assert_eq!(again.by_token(&b.token).unwrap().scope, Scope::Browser);

        // De antes: todo en `phones.json`.
        let mut all = read("phones.json");
        all.extend(read("browsers.json"));
        std::fs::remove_file(dir.path().join("browsers.json")).unwrap();
        std::fs::write(&path, serde_json::to_vec(&all).unwrap()).unwrap();
        let migrated = Phones::load(path.clone());
        assert_eq!(migrated.list().len(), 2);
        assert_eq!(read("phones.json").len(), 1);
        assert_eq!(read("phones.json")[0]["name"], "tel");
        assert_eq!(read("browsers.json")[0]["id"], b.id.as_str());

        // La misma clave como teléfono en `phones.json` (un nido de antes la volvió a emparejar):
        // vale la de `browsers.json`, y sale de `phones.json`.
        let mut phone = read("browsers.json")[0].clone();
        phone["id"] = "otro-id".into();
        phone["token"] = "otro-token".into();
        phone.as_object_mut().unwrap().remove("scope");
        let mut all = read("phones.json");
        all.push(phone);
        std::fs::write(&path, serde_json::to_vec(&all).unwrap()).unwrap();
        let fixed = Phones::load(path.clone());
        assert_eq!(fixed.list().len(), 2);
        assert!(fixed.by_token("otro-token").is_none());
        assert_eq!(read("phones.json").len(), 1);

        // Una entrada de `browsers.json` que no se entiende no se lleva las demás.
        let mut all = read("browsers.json");
        all.push(serde_json::json!({"id": 7}));
        std::fs::write(
            dir.path().join("browsers.json"),
            serde_json::to_vec(&all).unwrap(),
        )
        .unwrap();
        let tolerant = Phones::load(path.clone());
        assert_eq!(tolerant.list().len(), 2);
        assert_eq!(tolerant.by_token(&b.token).unwrap().scope, Scope::Browser);
    }

    #[tokio::test]
    async fn pairing_again_replaces_the_old_id() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path(), None);
        let server_key = host.id.public.to_vec();
        let offer = host
            .pairing
            .offer_standing(&host.id, &[], None, 30)
            .unwrap();
        let psk = psk_of(&offer.uri);
        let phone = Phone::new();
        assert!(phone.pair(&host, &server_key, &psk).await.is_some());
        let first = host.phones.lock().unwrap().list()[0].id.clone();
        assert!(
            host.replaced.lock().unwrap().is_empty(),
            "el primero no sustituye a nadie"
        );
        // Otro dispositivo no toca al primero.
        assert!(Phone::new().pair(&host, &server_key, &psk).await.is_some());
        assert!(host.replaced.lock().unwrap().is_empty());
        assert!(phone.pair(&host, &server_key, &psk).await.is_some());
        assert_eq!(
            host.replaced.lock().unwrap().as_slice(),
            std::slice::from_ref(&first)
        );
        let ids: Vec<String> = host
            .phones
            .lock()
            .unwrap()
            .list()
            .iter()
            .map(|p| p.id.clone())
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(!ids.contains(&first));
    }

    /// La cuenta del hub va en la información de conexión, al emparejar y al conectar; sin ella,
    /// no va la clave (una app anterior a las cuentas no la espera, y sin ella usa el idioma del
    /// teléfono).
    #[tokio::test]
    async fn the_connection_info_has_the_account() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path(), None);
        let server_key = host.id.public;
        // Cada emparejamiento, con un código nuevo (son de un solo uso).
        let pair = async |phone: &Phone| {
            let psk = psk_of(&host.pairing.offer(&host.id, &[], None).uri);
            phone
                .pair(&host, &server_key, &psk)
                .await
                .expect("empareja")
        };
        let phone = Phone::new();

        // Sin cuenta: ni al emparejar ni al conectar.
        let reply = pair(&phone).await;
        assert!(reply.get("account").is_none(), "{reply}");
        let (_, _, _, info) = phone.connect_info(&host, &server_key).await.unwrap();
        assert!(info.get("account").is_none(), "{info}");

        // Con cuenta: tal cual, también anónima.
        let account = serde_json::json!({ "name": "mirlo-sereno", "lang": "en" });
        *host.account.lock().unwrap() = Some(account.clone());
        let (_, _, _, info) = phone.connect_info(&host, &server_key).await.unwrap();
        assert_eq!(info["account"], account);
        assert_eq!(info["name"], "equipo");
        let other = Phone::new();
        assert_eq!(pair(&other).await["account"], account);
        let anonymous = serde_json::json!({ "name": null, "lang": null });
        *host.account.lock().unwrap() = Some(anonymous.clone());
        let (_, _, _, info) = other.connect_info(&host, &server_key).await.unwrap();
        assert_eq!(info["account"], anonymous);

        // Una cuenta que no cabría en la respuesta no va, y se empareja y se conecta igual.
        let huge = serde_json::json!({ "name": "x".repeat(70_000), "lang": "es" });
        *host.account.lock().unwrap() = Some(huge);
        let third = Phone::new();
        let reply = pair(&third).await;
        assert!(reply.get("account").is_none());
        assert!(reply["token"].is_string());
        let (_, _, _, info) = third.connect_info(&host, &server_key).await.unwrap();
        assert!(info.get("account").is_none());
    }

    /// Lo que cabe se mide con todo lo que va a ir, el grupo también: una cuenta que solo
    /// cabría sin el grupo no va, y una que cabe con él, sí.
    #[test]
    fn the_account_fits_with_the_group() {
        let dir = tempfile::tempdir().unwrap();
        let (mac, viejo) = (
            new_identity(dir.path(), "mac"),
            new_identity(dir.path(), "viejo"),
        );
        let host = group_host(dir.path(), &mac, &viejo);
        let base = serde_json::json!({ "token": "t", "push_key": "k", "name": "equipo" });
        let info = |account: serde_json::Value| {
            *host.account.lock().unwrap() = Some(account);
            let mut reply = base.clone();
            add_group_info(&*host, &mut reply, false);
            reply
        };
        let account = |name: String| serde_json::json!({ "name": name, "lang": "es" });

        // Con una cuenta normal, va todo.
        let reply = info(account("mirlo-sereno".into()));
        assert_eq!(reply["account"]["name"], "mirlo-sereno");
        assert!(reply["group"].as_array().is_some_and(|g| !g.is_empty()));

        // Un nombre que deja la respuesta entera un byte por encima del tope.
        let tight = reply.to_string().len() - "mirlo-sereno".len();
        let huge = "x".repeat(MAX_MSG - MSG2_OVERHEAD + 1 - tight);
        let mut without_group = base.clone();
        without_group["account"] = account(huge.clone());
        assert!(without_group.to_string().len() + MSG2_OVERHEAD <= MAX_MSG);
        // Un byte menos, justo en el tope: va.
        let reply = info(account(huge[1..].to_owned()));
        assert!(reply["account"].is_object(), "no va la cuenta");
        assert_eq!(reply.to_string().len() + MSG2_OVERHEAD, MAX_MSG);
        let reply = info(account(huge));
        assert!(reply.get("account").is_none(), "va la cuenta");
        assert!(reply["group"].as_array().is_some_and(|g| !g.is_empty()));
        assert!(reply.to_string().len() + MSG2_OVERHEAD <= MAX_MSG);
    }

    #[tokio::test]
    async fn pair_once_then_connect_and_tunnel() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        // Un «servidor HTTP» de eco para los flujos.
        let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = echo.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = echo.accept().await {
                tokio::spawn(async move {
                    let (mut r, mut w) = s.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });
        let host = test_host(dir.path(), Some(addr));
        let server_key = host.id.public;
        let offer = host
            .pairing
            .offer(&host.id, &["http://10.0.0.1:7690".into()], None);
        assert!(offer.uri.starts_with("nido://pair?k="));
        let psk = psk_of(&offer.uri);

        // Con un secreto equivocado no empareja ni gasta el bueno.
        let phone = Phone::new();
        assert!(phone.pair(&host, &server_key, &[7u8; 32]).await.is_none());
        let reply = phone
            .pair(&host, &server_key, &psk)
            .await
            .expect("empareja");
        let token = reply["token"].as_str().unwrap().to_owned();
        assert_eq!(reply["name"], "equipo");
        assert_eq!(
            B64.decode(reply["push_key"].as_str().unwrap())
                .unwrap()
                .len(),
            32
        );
        assert!(host.phones.lock().unwrap().token_ok(&token));
        // Y se avisa (que una sesión no empareje un teléfono sin que se sepa).
        let paired = host.phones.lock().unwrap().list()[0].name.clone();
        assert_eq!(
            *host.events.lock().unwrap(),
            vec![format!("dispositivo: {paired}")]
        );
        // De un solo uso.
        assert!(Phone::new().pair(&host, &server_key, &psk).await.is_none());

        // Un teléfono no emparejado no pasa.
        assert!(Phone::new().connect(&host, &server_key).await.is_none());

        // El emparejado abre un flujo y lo que manda vuelve (eco).
        let (mut noise, tx, mut rx) = phone.connect(&host, &server_key).await.expect("conecta");
        let mut buf = vec![0u8; 65535];
        for f in [
            frame(FRAME_OPEN, 7, &[]),
            frame(FRAME_DATA, 7, b"hola nido"),
        ] {
            let n = noise.write_message(&f, &mut buf).unwrap();
            tx.send(buf[..n].to_vec()).await.unwrap();
        }
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let mut plain = vec![0u8; 65535];
        let n = noise.read_message(&msg, &mut plain).unwrap();
        assert_eq!(
            parse_frame(&plain[..n]),
            Some((FRAME_DATA, 7, &b"hola nido"[..]))
        );

        // Quitado el teléfono, el canal se corta en el siguiente mensaje.
        let id = host.phones.lock().unwrap().list()[0].id.clone();
        assert!(host.phones.lock().unwrap().remove(&id).unwrap());
        let n = noise
            .write_message(&frame(FRAME_DATA, 7, b"x"), &mut buf)
            .unwrap();
        tx.send(buf[..n].to_vec()).await.unwrap();
        let end = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap();
        assert!(end.is_none(), "cerrado");
    }

    /// Vectores para comprobar el Noise de la app (Dart) contra `snow`: handshakes completos con
    /// claves fijas. Se guardan en `tests/noise_vectors.json` (la app lleva una copia); con
    /// `NIDO_WRITE_VECTORS=1` se regeneran.
    #[test]
    fn noise_vectors() {
        fn run(pattern: &'static str, psk: Option<&[u8; 32]>) -> serde_json::Value {
            let key = |b: u8| [b; 32];
            let (is, rs, ie, re) = (key(1), key(2), key(3), key(4));
            let rs_pub = x25519_public(&rs);
            let mut ib = builder(pattern)
                .local_private_key(&is)
                .unwrap()
                .remote_public_key(&rs_pub)
                .unwrap()
                .fixed_ephemeral_key_for_testing_only(&ie)
                .prologue(PROLOGUE)
                .unwrap();
            let mut rb = builder(pattern)
                .local_private_key(&rs)
                .unwrap()
                .fixed_ephemeral_key_for_testing_only(&re)
                .prologue(PROLOGUE)
                .unwrap();
            if let Some(p) = psk {
                ib = ib.psk(1, p).unwrap();
                rb = rb.psk(1, p).unwrap();
            }
            let (mut i, mut r) = (ib.build_initiator().unwrap(), rb.build_responder().unwrap());
            let mut m = vec![0u8; 65535];
            let mut p = vec![0u8; 65535];
            let (p1, p2) = (br#"{"name":"iPhone"}"#, br#"{"token":"t"}"#);
            let n = i.write_message(p1, &mut m).unwrap();
            let msg1 = m[..n].to_vec();
            r.read_message(&msg1, &mut p).unwrap();
            let n = r.write_message(p2, &mut m).unwrap();
            let msg2 = m[..n].to_vec();
            i.read_message(&msg2, &mut p).unwrap();
            let (mut i, mut r) = (
                i.into_transport_mode().unwrap(),
                r.into_transport_mode().unwrap(),
            );
            let n = i.write_message(b"hola nido", &mut m).unwrap();
            let t1 = m[..n].to_vec();
            r.read_message(&t1, &mut p).unwrap();
            let n = i.write_message(b"otra vez", &mut m).unwrap();
            let t2 = m[..n].to_vec();
            let n = r.write_message("adiós".as_bytes(), &mut m).unwrap();
            let t3 = m[..n].to_vec();
            serde_json::json!({
                "pattern": pattern,
                "prologue": hex(PROLOGUE),
                "init_static": hex(&is), "resp_static": hex(&rs), "resp_static_pub": hex(&rs_pub),
                "init_static_pub": hex(&x25519_public(&is)),
                "init_ephemeral": hex(&ie), "resp_ephemeral": hex(&re),
                "psk": psk.map(|p| hex(p)),
                "payload1": hex(p1), "msg1": hex(&msg1),
                "payload2": hex(p2), "msg2": hex(&msg2),
                "transport": [
                    {"from": "init", "plain": hex(b"hola nido"), "cipher": hex(&t1)},
                    {"from": "init", "plain": hex(b"otra vez"), "cipher": hex(&t2)},
                    {"from": "resp", "plain": hex("adiós".as_bytes()), "cipher": hex(&t3)},
                ],
            })
        }
        let v = serde_json::json!([
            run(CONNECT, None),
            run(PAIR, Some(&[9u8; 32])),
            run(CONNECT_WEB, None),
            run(PAIR_WEB, Some(&[9u8; 32])),
        ]);
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/noise_vectors.json");
        let text = serde_json::to_string_pretty(&v).unwrap() + "\n";
        if std::env::var_os("NIDO_WRITE_VECTORS").is_some() {
            std::fs::write(&path, &text).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            text,
            "vectores de {}",
            path.display()
        );
    }

    /// El primer mensaje de `MODE_PEER` en claro: la petición, con su hora (ms).
    fn req(method: &str, params: serde_json::Value, at: u64) -> Vec<u8> {
        serde_json::json!({"method": method, "params": params, "at": at})
            .to_string()
            .into_bytes()
    }

    fn now() -> u64 {
        crate::group::now_ms()
    }

    fn failed(code: u16, msg: &str) -> Option<serde_json::Value> {
        Some(serde_json::json!({"error": msg, "code": code}))
    }

    #[tokio::test]
    async fn peer_answers_only_live_members() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (mac, viejo) = (
            new_identity(dir.path(), "mac"),
            new_identity(dir.path(), "viejo"),
        );
        let host = group_host(dir.path(), &mac, &viejo);
        let params = serde_json::json!({"caller": {"id": "ab12", "name": "padre"}});
        // Un miembro vivo: quién es (por su clave) y lo que pidió.
        let r = ask_peer(&host, &mac, &req("sessions", params.clone(), now())).await;
        assert_eq!(
            r,
            Some(serde_json::json!({"ok": {
                "member": "mac-id", "method": "sessions", "params": params
            }}))
        );
        // Un error de quien atiende sale como `error`, con su código.
        let r = ask_peer(&host, &mac, &req("falla", serde_json::json!({}), now())).await;
        assert_eq!(r, failed(409, "no se pudo"));
        // Una petición que no se entiende, también (400).
        let r = ask_peer(&host, &mac, b"no es json")
            .await
            .expect("contesta");
        assert!(r["error"].is_string(), "{r}");
        assert_eq!(r["code"], 400);
        // Ni a uno que salió del grupo ni a uno de fuera: nada.
        let p = req("sessions", params.clone(), now());
        assert_eq!(ask_peer(&host, &viejo, &p).await, None);
        let otro = new_identity(dir.path(), "otro");
        assert_eq!(ask_peer(&host, &otro, &p).await, None);
        // Sin grupo, tampoco.
        let solo = test_host(&dir.path().join("solo"), None);
        assert_eq!(ask_peer(&solo, &mac, &p).await, None);
    }

    #[tokio::test]
    async fn peer_rejects_replays_and_stale_requests() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (mac, viejo) = (
            new_identity(dir.path(), "mac"),
            new_identity(dir.path(), "viejo"),
        );
        let host = group_host(dir.path(), &mac, &viejo);
        let stale = failed(409, "petición caducada o repetida");
        assert_eq!(
            crate::i18n::english("petición caducada o repetida"),
            "expired or repeated request"
        );
        // El mismo primer mensaje dos veces (lo que haría un hub que lo repite): la segunda, no.
        // Dos iniciadores con la misma efímera dan el mismo mensaje y saben leer cada respuesta.
        let initiator = || {
            builder(CONNECT)
                .local_private_key(&mac.private)
                .unwrap()
                .remote_public_key(&host.id.public)
                .unwrap()
                .fixed_ephemeral_key_for_testing_only(&[5u8; 32])
                .prologue(PROLOGUE)
                .unwrap()
                .build_initiator()
                .unwrap()
        };
        let payload = req("sessions", serde_json::json!({}), now());
        let (mut a, mut b) = (initiator(), initiator());
        let mut m = vec![0u8; MAX_MSG];
        let n = a.write_message(&payload, &mut m).unwrap();
        let mut first = vec![MODE_PEER];
        first.extend_from_slice(&m[..n]);
        let n = b.write_message(&payload, &mut m).unwrap();
        assert_eq!(&m[..n], &first[1..], "el mismo mensaje");
        let read = |hs: &mut snow::HandshakeState, reply: &[u8]| {
            let mut p = vec![0u8; MAX_MSG];
            let n = hs.read_message(reply, &mut p).unwrap();
            serde_json::from_slice::<serde_json::Value>(&p[..n]).unwrap()
        };
        let reply = exchange_with(&host, first.clone()).await.unwrap();
        assert_eq!(read(&mut a, &reply)["ok"]["method"], "sessions");
        let reply = exchange_with(&host, first).await.unwrap();
        assert_eq!(Some(read(&mut b, &reply)), stale);
        // Una petición de hace más de un minuto, o de más de un minuto en el futuro, tampoco.
        for at in [now() - 61_000, now() + 61_000, 0] {
            let r = ask_peer(&host, &mac, &req("sessions", serde_json::json!({}), at)).await;
            assert_eq!(r, stale, "{at}");
        }
        // Dentro del margen, sí (en un nido que arrancó antes).
        let host = group_host_since(dir.path(), &mac, &viejo, now() - 60_000);
        for at in [now() - 30_000, now() + 30_000] {
            let r = ask_peer(&host, &mac, &req("sessions", serde_json::json!({}), at)).await;
            assert_eq!(r.unwrap()["ok"]["method"], "sessions", "{at}");
        }
    }

    #[tokio::test]
    async fn peer_rejects_requests_from_before_a_restart() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (mac, viejo) = (
            new_identity(dir.path(), "mac"),
            new_identity(dir.path(), "viejo"),
        );
        let at = now();
        let payload = req("sessions", serde_json::json!({}), at);
        // Dos iniciadores con la misma efímera: el mismo primer mensaje, y cada uno lee su
        // respuesta.
        let host = group_host_since(dir.path(), &mac, &viejo, at - 1_000);
        let initiator = || {
            builder(CONNECT)
                .local_private_key(&mac.private)
                .unwrap()
                .remote_public_key(&host.id.public)
                .unwrap()
                .fixed_ephemeral_key_for_testing_only(&[6u8; 32])
                .prologue(PROLOGUE)
                .unwrap()
                .build_initiator()
                .unwrap()
        };
        let ask_with = |hs: &mut snow::HandshakeState| {
            let mut m = vec![0u8; MAX_MSG];
            let n = hs.write_message(&payload, &mut m).unwrap();
            let mut first = vec![MODE_PEER];
            first.extend_from_slice(&m[..n]);
            first
        };
        let read = |hs: &mut snow::HandshakeState, reply: &[u8]| {
            let mut p = vec![0u8; MAX_MSG];
            let n = hs.read_message(reply, &mut p).unwrap();
            serde_json::from_slice::<serde_json::Value>(&p[..n]).unwrap()
        };
        let (mut a, mut b) = (initiator(), initiator());
        let first = ask_with(&mut a);
        assert_eq!(ask_with(&mut b), first, "el mismo mensaje");
        let reply = exchange_with(&host, first.clone()).await.unwrap();
        assert_eq!(read(&mut a, &reply)["ok"]["method"], "sessions");
        // Reiniciado (lo ya visto se olvida), el hub repite el mensaje dentro del minuto: es de
        // antes de arrancar, no vale.
        let again = group_host_since(dir.path(), &mac, &viejo, at + 1);
        let reply = exchange_with(&again, first).await.unwrap();
        assert_eq!(
            read(&mut b, &reply),
            serde_json::json!({"error": "petición caducada o repetida", "code": 409})
        );
        // Una nueva, de después de arrancar, sí.
        let fresh = ask_peer(
            &again,
            &mac,
            &req("sessions", serde_json::json!({}), at + 2),
        )
        .await;
        assert_eq!(fresh.unwrap()["ok"]["method"], "sessions");
    }

    #[test]
    fn replays_are_kept_two_minutes() {
        let r = PeerReplays::default();
        let t0 = Instant::now();
        assert!(r.first_time(&[1; 32], t0));
        assert!(!r.first_time(&[1; 32], t0 + Duration::from_secs(119)));
        assert!(
            !r.first_time(&[1; 32], t0 + PEER_REPLAY),
            "en el borde, aún"
        );
        assert!(r.first_time(&[2; 32], t0 + Duration::from_secs(1)));
        // Pasados los 120 s se olvida (ya lo rechaza la hora de la petición).
        assert!(r.first_time(&[3; 32], t0 + Duration::from_millis(120_500)));
        assert_eq!(r.len(), 2, "el primero, fuera al apuntar otro");
    }

    #[tokio::test]
    async fn peer_reply_too_large_is_an_error() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (mac, viejo) = (
            new_identity(dir.path(), "mac"),
            new_identity(dir.path(), "viejo"),
        );
        let host = group_host(dir.path(), &mac, &viejo);
        let r = ask_peer(&host, &mac, &req("grande", serde_json::json!({}), now())).await;
        assert_eq!(r, failed(502, "la respuesta es demasiado grande"));
    }

    #[test]
    fn peer_reply_fits_one_noise_message() {
        // Lo que ocupa `{"ok":"…"}` con `n` letras.
        let ok = |n: usize| Ok(serde_json::json!("x".repeat(n)));
        let wrap = r#"{"ok":""}"#.len();
        let exact = peer_reply(ok(PEER_ROOM - wrap));
        assert_eq!(exact.len(), PEER_ROOM);
        let over = peer_reply(ok(PEER_ROOM - wrap + 1));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&over).unwrap(),
            serde_json::json!({"error": "la respuesta es demasiado grande", "code": 502})
        );
        // Lo que cabe, cabe de verdad en el segundo mensaje del IK.
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (new_identity(dir.path(), "a"), new_identity(dir.path(), "b"));
        let (_, first) = Dial::start_mode(&a, &b.public, None, MODE_PEER, b"{}").unwrap();
        let mut hs = builder(CONNECT)
            .local_private_key(&b.private)
            .unwrap()
            .prologue(PROLOGUE)
            .unwrap()
            .build_responder()
            .unwrap();
        assert_eq!(first[0], MODE_PEER);
        hs.read_message(&first[1..], &mut vec![0u8; MAX_MSG])
            .unwrap();
        let mut msg2 = vec![0u8; MAX_MSG];
        assert_eq!(hs.write_message(&exact, &mut msg2).unwrap(), MAX_MSG);
        // Un error enorme también se sustituye.
        let big_err = peer_reply(Err((500, "e".repeat(70_000))));
        assert!(big_err.len() <= PEER_ROOM);
    }

    /// Sincroniza `from` con `host` mandando `state`: lo que le devuelve (`None`: nada).
    async fn sync_with<H: Host>(
        host: &Arc<H>,
        from: &Identity,
        state: &crate::group::State,
    ) -> Option<crate::group::State> {
        let body = serde_json::to_vec(state).unwrap();
        let (dial, first) = Dial::start(from, &host.identity().public, None, &body).unwrap();
        let reply = exchange_with(host, first).await.ok()?;
        Some(serde_json::from_slice(&dial.finish(&reply).expect("descifra")).unwrap())
    }

    /// Un equipo ya sacado del grupo aún sincroniza (para enterarse), pero sin el llavero del
    /// tablero en ningún sentido: ni se lleva nuestras claves ni nos cuela las suyas.
    #[tokio::test]
    async fn a_removed_member_syncs_without_keys() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (mac, viejo) = (
            new_identity(dir.path(), "mac"),
            new_identity(dir.path(), "viejo"),
        );
        let host = group_host(dir.path(), &mac, &viejo);
        let g = host.group.as_ref().unwrap();
        let ours = g.ensure_board_key().unwrap();
        let theirs = || crate::group::State {
            keys: vec![crate::group::BoardKey::generate(now() + 60_000).unwrap()],
            ..Default::default()
        };

        // El quitado se entera de que está fuera, pero sin claves.
        let sent = theirs();
        let reply = sync_with(&host, &viejo, &sent).await.expect("contesta");
        assert!(reply.keys.is_empty(), "al quitado no van las claves");
        assert!(
            reply
                .members
                .iter()
                .any(|m| m.id == "viejo-id" && m.removed),
            "sí se entera de que está fuera"
        );
        let ring = g.board_keys();
        assert_eq!(ring.current(), Some(&ours), "su clave no entra");
        assert!(ring.keys.iter().all(|k| k.kid != sent.keys[0].kid));

        // Un miembro vivo, en cambio, las recibe y las da.
        let sent = theirs();
        let reply = sync_with(&host, &mac, &sent).await.expect("contesta");
        assert!(reply.keys.iter().any(|k| k.kid == ours.kid));
        assert!(
            g.board_keys()
                .keys
                .iter()
                .any(|k| k.kid == sent.keys[0].kid)
        );

        // Y uno de fuera ni recibe respuesta.
        let otro = new_identity(dir.path(), "otro");
        assert_eq!(sync_with(&host, &otro, &theirs()).await, None);
    }

    /// Lo que manda un quitado no entra: ni se da de alta a sí mismo con una hora más nueva, ni
    /// cuela otros miembros, dispositivos o claves. Y sigue sin recibir el llavero.
    #[tokio::test]
    async fn a_removed_member_cannot_bring_itself_back() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (mac, viejo) = (
            new_identity(dir.path(), "mac"),
            new_identity(dir.path(), "viejo"),
        );
        let host = group_host(dir.path(), &mac, &viejo);
        let g = host.group.as_ref().unwrap();
        g.ensure_board_key().unwrap();
        let before = g.snapshot();
        let later = now() + 60_000;
        let member = |id: &str, key: &[u8; 32]| crate::group::Member {
            id: id.into(),
            key: B64.encode(key),
            name: id.into(),
            at: later,
            removed: false,
        };
        let intruso = new_identity(dir.path(), "intruso");
        let sent = crate::group::State {
            members: vec![
                member("viejo-id", &viejo.public),
                member("intruso-id", &intruso.public),
            ],
            devices: vec![crate::group::Device {
                key: B64.encode([9u8; 32]),
                name: "Colado".into(),
                at: later,
                removed: false,
            }],
            keys: vec![crate::group::BoardKey::generate(later).unwrap()],
            browsers: vec![],
            browser_tools: vec![],
        };
        let reply = sync_with(&host, &viejo, &sent).await.expect("contesta");
        assert!(reply.keys.is_empty());
        assert_eq!(g.snapshot(), before, "no entra nada de lo suyo");
        assert!(
            g.snapshot()
                .member_by_key(&B64.encode(viejo.public))
                .is_none()
        );
        assert!(!g.has_device(&[9u8; 32]));
        // En la siguiente, igual: sigue fuera y sin claves.
        let reply = sync_with(&host, &viejo, &sent).await.expect("contesta");
        assert!(reply.keys.is_empty(), "sigue sin claves");
        assert!(
            reply
                .members
                .iter()
                .any(|m| m.id == "viejo-id" && m.removed)
        );
        assert_eq!(g.snapshot(), before);
    }

    /// Volver al grupo es con una invitación nueva: entonces sincroniza como uno más y recibe
    /// el llavero.
    #[tokio::test]
    async fn a_removed_member_comes_back_with_an_invite() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (mac, viejo) = (
            new_identity(dir.path(), "mac"),
            new_identity(dir.path(), "viejo"),
        );
        let host = group_host(dir.path(), &mac, &viejo);
        let g = host.group.as_ref().unwrap();
        let ours = g.ensure_board_key().unwrap();
        let empty = crate::group::State::default();
        assert!(
            sync_with(&host, &viejo, &empty)
                .await
                .unwrap()
                .keys
                .is_empty()
        );

        g.invite("https://hub.ejemplo", "yo-id");
        let secret = g.current_invite().unwrap();
        let hello = serde_json::json!({"id": "viejo-id", "name": "Viejo", "state": empty});
        let (dial, first) = Dial::start(
            &viejo,
            &host.identity().public,
            Some(&secret),
            hello.to_string().as_bytes(),
        )
        .unwrap();
        let reply = exchange_with(&host, first).await.expect("contesta");
        let joined: crate::group::State =
            serde_json::from_slice(&dial.finish(&reply).unwrap()).unwrap();
        assert!(joined.keys.iter().any(|k| k.kid == ours.kid), "al unirse");
        assert_eq!(
            *host.events.lock().unwrap(),
            vec!["equipo: Viejo".to_owned()]
        );
        assert!(
            g.snapshot()
                .member_by_key(&B64.encode(viejo.public))
                .is_some()
        );

        // Ya dentro, sincroniza normal: da y recibe claves.
        let mine = crate::group::State {
            keys: vec![crate::group::BoardKey::generate(now()).unwrap()],
            ..Default::default()
        };
        let reply = sync_with(&host, &viejo, &mine).await.expect("contesta");
        assert!(reply.keys.iter().any(|k| k.kid == ours.kid));
        assert!(
            g.board_keys()
                .keys
                .iter()
                .any(|k| k.kid == mine.keys[0].kid)
        );
    }

    /// Un nido de pruebas con este grupo.
    fn host_with(dir: &Path, id: Identity, g: crate::group::Group) -> Arc<TestHost> {
        Arc::new(TestHost {
            id,
            pairing: Pairing::default(),
            phones: Mutex::new(Phones::load(dir.join("phones.json"))),
            addr: None,
            group: Some(g),
            replays: PeerReplays::default(),
            replaced: Default::default(),
            events: Default::default(),
            account: Default::default(),
        })
    }

    /// En una misma vuelta de `sync_members`, la respuesta de A dice que B ya está fuera: a B no
    /// se le manda nada (ni el llavero), y no se le deja resucitar con su respuesta.
    #[tokio::test]
    async fn a_member_removed_mid_round_is_skipped() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (da, db, dy) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("yo"),
        );
        let ida = Identity::load_or_create(&da.join("hub.key")).unwrap();
        let idb = Identity::load_or_create(&db.join("hub.key")).unwrap();
        let yo = Identity::load_or_create(&dy.join("hub.key")).unwrap();
        let (ka, kb, ky) = (
            B64.encode(ida.public),
            B64.encode(idb.public),
            B64.encode(yo.public),
        );
        // Nosotros: A y B vivos, y el llavero.
        let g = crate::group::Group::load(dy.join("group.json"), yo.public);
        g.set_self("yo-id", "Yo");
        g.add_member("a-mac", &ka, "A");
        g.add_member("b-viejo", &kb, "B");
        let ours = g.ensure_board_key().unwrap();
        // A ya sabe que B está fuera.
        let ga = crate::group::Group::load(da.join("group.json"), ida.public);
        ga.set_self("a-mac", "A");
        ga.add_member("yo-id", &ky, "Yo");
        ga.add_member("b-viejo", &kb, "B");
        assert!(ga.remove_member("b-viejo"));
        // B aún no: cree que sigue dentro.
        let gb = crate::group::Group::load(db.join("group.json"), idb.public);
        gb.set_self("b-viejo", "B");
        gb.add_member("yo-id", &ky, "Yo");
        gb.add_member("a-mac", &ka, "A");
        let a = host_with(&da, ida, ga);
        let b = host_with(&db, idb, gb);

        // A va antes que B: así la respuesta de A llega antes de llamar a B.
        let order: Vec<String> = g.others().into_iter().map(|m| m.id).collect();
        assert_eq!(order, ["a-mac", "b-viejo"]);
        let to_b = std::sync::atomic::AtomicUsize::new(0);
        let learned = sync_members(&g, &yo, |id, first| {
            let (a, b, to_b) = (a.clone(), b.clone(), &to_b);
            async move {
                match id.as_str() {
                    "a-mac" => exchange_with(&a, first).await,
                    "b-viejo" => {
                        to_b.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        exchange_with(&b, first).await
                    }
                    _ => Err("no está".into()),
                }
            }
        })
        .await;
        assert!(learned, "de A se aprende la baja");
        assert_eq!(
            to_b.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a B no se le llama"
        );
        assert!(
            matches!(g.peer_state(&kb), Some(crate::group::PeerState::Removed(_))),
            "B sigue fuera"
        );
        let gb = b.group.as_ref().unwrap();
        assert!(
            gb.board_keys().keys.iter().all(|k| k.kid != ours.kid),
            "B no tiene nuestras claves"
        );
        // A, que sigue dentro, sí las tiene.
        let ga = a.group.as_ref().unwrap();
        assert!(ga.board_keys().keys.iter().any(|k| k.kid == ours.kid));
    }

    #[tokio::test]
    async fn peer_request_round_trip_and_errors() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let (mac, viejo) = (
            new_identity(dir.path(), "mac"),
            new_identity(dir.path(), "viejo"),
        );
        let host = group_host(dir.path(), &mac, &viejo);
        let key = host.id.public;
        let params = serde_json::json!({"session": "ab12"});
        let r = peer_request(&mac, &key, "read", params.clone(), |f| {
            exchange_with(&host, f)
        })
        .await;
        assert_eq!(
            r,
            Ok(serde_json::json!({"member": "mac-id", "method": "read", "params": params}))
        );
        // El error del otro, con su código; dos seguidas valen (cada una con su efímera).
        for _ in 0..2 {
            let r = peer_request(&mac, &key, "falla", serde_json::json!({}), |f| {
                exchange_with(&host, f)
            })
            .await;
            assert_eq!(r, Err((409, "no se pudo".into())));
        }
        // Uno que ya no es del grupo no recibe respuesta: sin conexión o versión antigua (502).
        let r = peer_request(&viejo, &key, "read", serde_json::json!({}), |f| {
            exchange_with(&host, f)
        })
        .await;
        assert_eq!(r, Err((502, NO_PEER.into())));
        // Sin hub, o un equipo con una versión que no conoce el modo: lo mismo.
        let r = peer_request(&mac, &key, "read", serde_json::json!({}), |_| async {
            Err::<Vec<u8>, _>("no hay hub configurado".to_owned())
        })
        .await;
        assert_eq!(r, Err((502, NO_PEER.into())));
        // Una respuesta que no descifra (otro equipo con esa dirección, basura del hub).
        let r = peer_request(&mac, &key, "read", serde_json::json!({}), |_| async {
            Ok(vec![7u8; 80])
        })
        .await;
        assert_eq!(r, Err((502, "respuesta no válida del otro equipo".into())));
        // Una petición que no cabe en el primer mensaje.
        let big = serde_json::json!({"text": "x".repeat(70_000)});
        let r = peer_request(&mac, &key, "send", big, |f| exchange_with(&host, f)).await;
        assert_eq!(r, Err((413, "la petición es demasiado grande".into())));
        let en = crate::i18n::english;
        assert_eq!(en(NO_PEER), "no connection or old version");
        assert_eq!(
            en("la respuesta es demasiado grande"),
            "the reply is too large"
        );
        assert_eq!(
            en("la petición es demasiado grande"),
            "the request is too large"
        );
        assert_eq!(
            en("respuesta no válida del otro equipo"),
            "invalid reply from the other machine"
        );
        // Sin código, 502; sin `ok` ni `error`, no vale.
        assert_eq!(peer_answer(br#"{"error":"x"}"#), Err((502, "x".into())));
        assert_eq!(
            peer_answer(br#"{"error":"x","code":404}"#),
            Err((404, "x".into()))
        );
        assert!(peer_answer(br#"{"x":1}"#).is_err());
        assert_eq!(peer_answer(br#"{"ok":null}"#), Ok(serde_json::Value::Null));
    }

    #[test]
    fn frames_and_names() {
        assert_eq!(
            parse_frame(&frame(2, 0x01020304, b"ab")),
            Some((2, 0x01020304, &b"ab"[..]))
        );
        assert_eq!(parse_frame(b"\x01\x00"), None);
        assert_eq!(clean_name("  \u{7}  "), "teléfono");
        assert!(valid_handle("abcdefghijklmnopqrstuv"));
        assert!(!valid_handle("../etc"));
    }
}
