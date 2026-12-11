//! Secretos para el navegador: una sesión escribe un secreto en un campo de una página sin ver
//! nunca su valor (ver `docs/plans/2026-12-10-secretos-navegador-design.md`).
//!
//! - La sesión llama a `fill_secret {tabId, ref|coordinate, secret}` (la publica nido).
//! - nido pregunta a la extensión por el campo (`secret_target`), pide al usuario el valor y la
//!   aprobación de (navegador, origen, tipo de campo) si hace falta, sella el valor con la clave
//!   de la conexión de la extensión y se lo manda (`fill_secret` con `sealed`).
//! - Por navegador: una sesión puede emparejar uno (tiene el token principal); uno nuevo siempre
//!   pregunta, la pregunta dice cuándo se emparejó y cada emparejamiento avisa al teléfono.
//! - Todo eso, en el equipo de la SESIÓN: su almacén y su pregunta. Si el navegador está en otro
//!   equipo, el sobre va por el trabajo `MODE_PEER` de siempre; ese equipo nunca ve el valor.
//!
//! Aparte de los secretos de `secret` y `nido secrets` (`secrets.rs`): ni se mezclan ni se
//! comparten. El almacén va en `<state>/secrets/navegador/`, dentro de la carpeta que ningún
//! Claude de nido puede leer.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64U;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;
use tokio::sync::{Notify, watch};
use zeroize::Zeroizing;

use crate::browser::{CallResult, Listed};
use crate::mcp_api::{Fail, fail};
use crate::server::{AppState, error};

pub const ALG: &str = "x25519-hkdf-sha256-aes256gcm";
const INFO: &[u8] = b"nido-secret-v1";
/// Cuánto espera la pregunta al usuario.
pub const ASK_WAIT: Duration = crate::secrets::ASK_WAIT;
/// Lo más que ocupa un secreto.
pub const MAX_VALUE: usize = crate::secrets::MAX_VALUE;
/// Los ids de `tool_call` que elige quien sella: de 2^52 a 2^53 − 1. No chocan con los del
/// contador (que empieza en 1) y JavaScript los representa exactos.
pub const SEALED_IDS: std::ops::Range<u64> = (1 << 52)..(1 << 53);

const NO_SUPPORT: &str =
    "la extensión de este navegador no admite secretos (actualiza nido-chrome)";
const OLD_PEER: &str = "el equipo del navegador tiene un nido sin secretos para el navegador \
                        (actualízalo)";
const NOT_FIELD: &str =
    "ese campo no es de contraseña, usuario ni código de un solo uso: no se escribe un secreto ahí";
const BAD_TARGET: &str = "el navegador no dijo bien qué campo es";
const REJECTED: &str = "el usuario no aprobó «{}» para {}";
const EXPIRED: &str = "nadie contestó en 15 minutos";
const CLOSED: &str = "la sesión dejó de esperar";
const BUSY_SESSION: &str = "esta sesión ya espera otro secreto";
const BUSY_NAME: &str = "«{}» ya espera al usuario; vuelve a intentarlo cuando acabe";
const NO_DEVICES: &str = "no hay dónde preguntar: ni teléfono ni web emparejados con nido";
const GONE: &str = "el secreto «{}» ya no existe";
const BROWSER_ERROR: &str = "the browser reported an error";
const CHANGED: &str = "el navegador ya no es el que se aprobó: vuelve a intentarlo";
const NOT_WRITTEN: &str = "the browser did not write the secret ({})";
const EXISTS: &str = "el secreto ya existe";
const NOT_DEVICE: &str = "solo un teléfono o una web emparejados pueden contestar un secreto";
const TOO_NEW: &str = "este dispositivo es demasiado nuevo para aprobar";
/// Lo que tiene que llevar emparejado un dispositivo para contestar (y desde antes de la
/// pregunta): uno que acaba de emparejar una sesión no puede aprobarse a sí mismo al momento.
pub const MIN_DEVICE_AGE: Duration = Duration::from_secs(3600);
/// Los errores de `fill_secret` que la extensión puede contar: su texto empieza por uno de
/// estos. Lo demás no llega a la sesión (podría llevar algo de la página o del valor).
pub const EXTENSION_CODES: [&str; 8] = [
    "secret_key_stale",
    "tab_tainted",
    "target_changed",
    "field_not_found",
    "field_not_editable",
    "tab_not_found",
    "bad_envelope",
    "replayed_id",
];

/// El código del error de la extensión, si empieza por uno conocido (solo, o seguido de `:`
/// o un espacio).
pub fn extension_code(text: &str) -> Option<&'static str> {
    EXTENSION_CODES.into_iter().find(|c| {
        text.strip_prefix(c)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', ' ']))
    })
}

/// Un nombre de secreto de navegador: `[a-z0-9_-]{1,64}`.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

// ---------- La clave de la extensión y el sobre ----------

/// La clave pública de una conexión de la extensión (la del `hello`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretKey {
    pub public: [u8; 32],
    pub kid: String,
}

fn kid_of(public: &[u8; 32]) -> String {
    B64U.encode(&sha2::Sha256::digest(public)[..8])
}

impl SecretKey {
    /// La de `{alg, pub, kid}`, si está bien: el algoritmo, 32 bytes y el `kid` que cuadra.
    pub fn parse(v: &Value) -> Option<Self> {
        if v.get("alg").and_then(Value::as_str) != Some(ALG) {
            return None;
        }
        let raw = B64U.decode(v.get("pub")?.as_str()?).ok()?;
        let public: [u8; 32] = raw.try_into().ok()?;
        let kid = v.get("kid")?.as_str()?;
        (kid == kid_of(&public)).then(|| Self {
            public,
            kid: kid.to_owned(),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({"alg": ALG, "pub": B64U.encode(self.public), "kid": self.kid})
    }
}

/// El sobre: lo que va en `input.sealed` del `fill_secret` de la extensión.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Sealed {
    pub kid: String,
    pub epk: String,
    pub nonce: String,
    pub ct: String,
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("aleatorio");
    b
}

/// Un id de `tool_call` para un sobre (ver `SEALED_IDS`).
pub fn sealed_id() -> u64 {
    let r = u64::from_le_bytes(random::<8>());
    SEALED_IDS.start + r % (SEALED_IDS.end - SEALED_IDS.start)
}

fn aad(browser_id: &str, call_id: u64) -> String {
    format!("nido-secret-v1|{browser_id}|{call_id}")
}

/// Sella `plaintext` para `key`, para el `tool_call` `call_id` del navegador `browser_id`.
pub fn seal(key: &SecretKey, browser_id: &str, call_id: u64, plaintext: &[u8]) -> Sealed {
    seal_with(
        Zeroizing::new(random::<32>()),
        random::<12>(),
        key,
        browser_id,
        call_id,
        plaintext,
    )
}

fn seal_with(
    eph: Zeroizing<[u8; 32]>,
    nonce: [u8; 12],
    key: &SecretKey,
    browser_id: &str,
    call_id: u64,
    plaintext: &[u8],
) -> Sealed {
    let eph = x25519_dalek::StaticSecret::from(*eph);
    let epk = x25519_dalek::PublicKey::from(&eph);
    let shared = eph.diffie_hellman(&x25519_dalek::PublicKey::from(key.public));
    let mut salt = [0u8; 64];
    salt[..32].copy_from_slice(epk.as_bytes());
    salt[32..].copy_from_slice(&key.public);
    let hk = hkdf::Hkdf::<sha2::Sha256>::new(Some(&salt), shared.as_bytes());
    let mut okm = Zeroizing::new([0u8; 32]);
    hk.expand(INFO, &mut *okm).expect("32 bytes de HKDF");
    let aad = aad(browser_id, call_id);
    let ct = Aes256Gcm::new((&*okm).into())
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: aad.as_bytes(),
            },
        )
        .expect("cifrar con AES-GCM");
    Sealed {
        kid: key.kid.clone(),
        epk: B64U.encode(epk.as_bytes()),
        nonce: B64U.encode(nonce),
        ct: B64U.encode(ct),
    }
}

/// El texto en claro del sobre: solo el par aprobado para este campo.
fn plaintext(name: &str, value: &str, origin: &str, kind: Kind) -> Zeroizing<Vec<u8>> {
    #[derive(Serialize)]
    struct Plain<'a> {
        v: u8,
        name: &'a str,
        value: &'a str,
        origins: [&'a str; 1],
        fields: [&'a str; 1],
    }
    Zeroizing::new(
        serde_json::to_vec(&Plain {
            v: 1,
            name,
            value,
            origins: [origin],
            fields: [kind.as_str()],
        })
        .expect("JSON del sobre"),
    )
}

// ---------- El campo (`secret_target`) ----------

/// El tipo de un campo donde se puede escribir un secreto.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Password,
    Username,
    Otp,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Password => "password",
            Kind::Username => "username",
            Kind::Otp => "otp",
        }
    }

    fn of(s: &str) -> Option<Self> {
        match s {
            "password" => Some(Kind::Password),
            "username" => Some(Kind::Username),
            "otp" => Some(Kind::Otp),
            _ => None,
        }
    }
}

/// Lo que dijo la extensión del campo, ya comprobado y recortado para enseñarlo.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub origin: String,
    pub url: String,
    pub top_origin: String,
    pub top_url: String,
    pub title: String,
    pub kind: Kind,
    pub label: String,
}

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Un origen web: `http(s)://host[:puerto]`, sin ruta.
fn web_origin(o: &str) -> bool {
    let rest = o
        .strip_prefix("https://")
        .or_else(|| o.strip_prefix("http://"));
    rest.is_some_and(|r| {
        !r.is_empty()
            && r.len() <= 300
            && !r.contains(['/', '?', '#', '@', ' '])
            && !r.chars().any(char::is_control)
    })
}

/// `url` es de `origin`.
fn url_of(url: &str, origin: &str) -> bool {
    url.strip_prefix(origin)
        .is_some_and(|r| r.is_empty() || r.starts_with(['/', '?', '#']))
}

/// El primer texto de un `tool_result`.
pub fn first_text(result: &Value) -> &str {
    result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|c| c.get("text").and_then(Value::as_str))
        .unwrap_or("")
}

fn is_error(result: &Value) -> bool {
    result.get("is_error").and_then(Value::as_bool) == Some(true)
}

/// Lo que contestó la extensión a `secret_target`. `Err` con un `tool_result` de error: el suyo
/// (se pasa a la sesión) o el de nido (kind null, origen raro…).
pub fn parse_target(result: &Value) -> Result<Target, Value> {
    if is_error(result) {
        return Err(result.clone());
    }
    let bad = || {
        Err(crate::browser::text_result(
            &crate::i18n::tr(BAD_TARGET),
            true,
        ))
    };
    let Ok(v) = serde_json::from_str::<Value>(first_text(result)) else {
        return bad();
    };
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
    let field = v.get("field").cloned().unwrap_or(Value::Null);
    let kind = match field.get("kind") {
        Some(Value::String(k)) => Kind::of(k),
        _ => None,
    };
    let Some(kind) = kind else {
        return Err(crate::browser::text_result(
            &crate::i18n::tr(NOT_FIELD),
            true,
        ));
    };
    let (origin, url) = (s("origin"), s("url"));
    let top_origin = if s("top_origin").is_empty() {
        origin
    } else {
        s("top_origin")
    };
    let top_url = if s("top_url").is_empty() {
        url
    } else {
        s("top_url")
    };
    if !web_origin(origin) || !url_of(url, origin) || !web_origin(top_origin) {
        return bad();
    }
    Ok(Target {
        origin: origin.to_owned(),
        url: clip(url, 2048),
        top_origin: top_origin.to_owned(),
        top_url: clip(top_url, 2048),
        title: clip(s("title"), 200),
        kind,
        label: clip(
            field.get("label").and_then(Value::as_str).unwrap_or(""),
            200,
        ),
    })
}

// ---------- El almacén ----------

/// Dónde se escribe: en qué navegador (su id de nido, su equipo y la huella de su clave
/// estática), en qué origen (el del campo y el de la pestaña) y en qué tipo de campo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spot {
    pub browser: String,
    /// La clave pública del equipo en el que está emparejado, base64 (como `Member::key`).
    pub machine: String,
    /// `identity_of` de su clave estática: no cambia al reconectar.
    pub identity: String,
    pub origin: String,
    pub top_origin: String,
    pub kind: Kind,
}

/// Una aprobación: el secreto se puede escribir en los campos de tipo `kind` de `origin`
/// (dentro de `top_origin`) en el navegador `browser` de `machine` con la identidad `identity`.
/// Si algo de eso cambia, se pregunta otra vez.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub browser: String,
    #[serde(default)]
    pub machine: String,
    #[serde(default)]
    pub identity: String,
    pub origin: String,
    #[serde(default)]
    pub top_origin: String,
    pub kind: Kind,
    pub at: u64,
}

impl Approval {
    fn is(&self, at: &Spot) -> bool {
        self.browser == at.browser
            && self.machine == at.machine
            && self.identity == at.identity
            && self.origin == at.origin
            && self.top_origin == at.top_origin
            && self.kind == at.kind
    }
}

/// La huella de la clave estática de un navegador (su `Phone.key`, base64): b64url del sha256.
pub fn identity_of(key_b64: &str) -> Option<String> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(key_b64)
        .ok()?;
    Some(B64U.encode(sha2::Sha256::digest(&raw)))
}

/// Un secreto guardado. Sin `Debug`: lleva el valor.
#[derive(Serialize, Deserialize)]
struct Entry {
    name: String,
    value: String,
    at: u64,
    #[serde(default)]
    approvals: Vec<Approval>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.value);
    }
}

impl Entry {
    fn approved(&self, at: &Spot) -> bool {
        self.approvals.iter().any(|a| a.is(at))
    }

    /// Apunta la aprobación; `true` si es nueva.
    fn approve(&mut self, at: &Spot, now: u64) -> bool {
        if self.approved(at) {
            return false;
        }
        self.approvals.push(Approval {
            browser: at.browser.clone(),
            machine: at.machine.clone(),
            identity: at.identity.clone(),
            origin: at.origin.clone(),
            top_origin: at.top_origin.clone(),
            kind: at.kind,
            at: now,
        });
        true
    }
}

/// Lo que se enseña de un secreto: sin el valor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shown {
    pub name: String,
    pub at: u64,
    #[serde(default)]
    pub approvals: Vec<Approval>,
}

/// Los secretos de navegador de este equipo, en `<state>/secrets/navegador/`.
pub struct Store {
    /// `<state>/secrets`.
    base: PathBuf,
    dir: PathBuf,
    lock: std::sync::Mutex<()>,
}

/// Cómo está un secreto para un campo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Missing,
    NotApproved,
    Approved,
}

impl Store {
    pub fn new(secrets_dir: &Path) -> Self {
        Self {
            base: secrets_dir.to_owned(),
            dir: secrets_dir.join("navegador"),
            lock: std::sync::Mutex::new(()),
        }
    }

    fn one(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().expect("secretos de navegador")
    }

    fn path(&self, name: &str) -> io::Result<PathBuf> {
        if !valid_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "nombre de secreto no válido",
            ));
        }
        Ok(self.dir.join(format!("{name}.json")))
    }

    fn read(&self, name: &str) -> io::Result<Option<Entry>> {
        let bytes = match std::fs::read(self.path(name)?) {
            Ok(b) => Zeroizing::new(b),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        // Sin el error de serde: podría citar el valor.
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "secreto ilegible"))
    }

    fn write(&self, e: &Entry) -> io::Result<()> {
        crate::sys::create_private_dir_all(&self.dir)?;
        crate::sys::private_dir(&self.base)?;
        crate::sys::private_dir(&self.dir)?;
        // Los temporales de una escritura que se cortó (llevan el valor): fuera.
        crate::secrets::sweep_tmp(&self.dir, crate::registry::now_ms());
        let json = Zeroizing::new(serde_json::to_vec_pretty(e).map_err(io::Error::other)?);
        crate::secrets::write_private(&self.path(&e.name)?, &json)
    }

    pub fn standing(&self, name: &str, at: &Spot) -> io::Result<Standing> {
        let _one = self.one();
        Ok(match self.read(name)? {
            None => Standing::Missing,
            Some(e) if e.approved(at) => Standing::Approved,
            Some(_) => Standing::NotApproved,
        })
    }

    /// El valor, si está aprobado ahí.
    fn value_for(&self, name: &str, at: &Spot) -> io::Result<Option<Zeroizing<String>>> {
        let _one = self.one();
        let Some(mut e) = self.read(name)? else {
            return Ok(None);
        };
        if !e.approved(at) {
            return Ok(None);
        }
        Ok(Some(Zeroizing::new(std::mem::take(&mut e.value))))
    }

    /// Guarda un secreto nuevo con su primera aprobación. Si ya existe (lo creó otro mientras),
    /// `AlreadyExists`: ni se pisa el valor que había ni se tira el nuevo en silencio.
    pub fn create(&self, name: &str, value: &str, at: &Spot, now: u64) -> io::Result<()> {
        let _one = self.one();
        if self.read(name)?.is_some() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, EXISTS));
        }
        let mut e = Entry {
            name: name.to_owned(),
            value: value.to_owned(),
            at: now,
            approvals: Vec::new(),
        };
        e.approve(at, now);
        self.write(&e)
    }

    /// Aprueba un secreto que existe; `false` si no existe.
    pub fn approve(&self, name: &str, at: &Spot, now: u64) -> io::Result<bool> {
        let _one = self.one();
        let Some(mut e) = self.read(name)? else {
            return Ok(false);
        };
        if e.approve(at, now) {
            self.write(&e)?;
        }
        Ok(true)
    }

    /// Sin el valor: ni se lee como texto (`Shown` no tiene el campo y serde se lo salta).
    fn shown(&self, name: &str) -> Option<Shown> {
        let bytes = Zeroizing::new(std::fs::read(self.path(name).ok()?).ok()?);
        serde_json::from_slice(&bytes).ok()
    }

    pub fn list(&self) -> Vec<Shown> {
        let _one = self.one();
        crate::secrets::sweep_tmp(&self.dir, crate::registry::now_ms());
        let mut out: Vec<Shown> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|f| {
                let file = f.file_name().to_string_lossy().into_owned();
                self.shown(file.strip_suffix(".json")?)
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// `true` si algún secreto tiene una aprobación para ese navegador: el mismo id, en el mismo
    /// equipo y con la misma identidad (con otra, es otro navegador aunque diga el mismo id).
    pub fn has_approved(&self, at: &Spot) -> bool {
        self.list().iter().any(|s| {
            s.approvals.iter().any(|a| {
                a.browser == at.browser && a.machine == at.machine && a.identity == at.identity
            })
        })
    }

    /// Borra el secreto y todas sus aprobaciones.
    pub fn remove(&self, name: &str) -> io::Result<bool> {
        let _one = self.one();
        match std::fs::remove_file(self.path(name)?) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Quita las aprobaciones de `origin` (en todos los navegadores y de todos los tipos);
    /// `false` si no había ninguna.
    pub fn forget(&self, name: &str, origin: &str) -> io::Result<bool> {
        let _one = self.one();
        let Some(mut e) = self.read(name)? else {
            return Ok(false);
        };
        let before = e.approvals.len();
        e.approvals.retain(|a| a.origin != origin);
        if e.approvals.len() == before {
            return Ok(false);
        }
        self.write(&e)?;
        Ok(true)
    }
}

// ---------- La pregunta al usuario ----------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FieldView {
    pub kind: Kind,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WhoView {
    pub id: String,
    pub name: String,
    pub machine: String,
}

/// El navegador de una pregunta: con cuándo se emparejó, para que salte a la vista uno recién
/// emparejado (pudo emparejarlo una sesión).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BrowserView {
    pub id: String,
    pub name: String,
    pub machine: String,
    /// Cuándo se emparejó (ms).
    pub paired_at: u64,
}

/// Lo que ven la web y la app de una pregunta en curso (`SessionView::browser_secret`). Sin
/// nada del valor.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AskView {
    pub id: String,
    pub name: String,
    /// El secreto no existe: hay que teclear su valor.
    pub new: bool,
    pub url: String,
    pub origin: String,
    /// Solo si la pestaña es de otro origen (el campo está en un iframe).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_url: Option<String>,
    pub title: String,
    pub field: FieldView,
    pub browser: BrowserView,
    /// Ese navegador aún no ha recibido ningún secreto aprobado.
    pub first: bool,
    pub session: WhoView,
    pub since: u64,
    pub until: u64,
    /// Lo que se aprueba si el usuario dice que sí. No se enseña: está en lo de arriba.
    #[serde(skip)]
    pub spot: Spot,
}

/// Cómo acabó una pregunta.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Aprobada (y guardado lo que hiciera falta).
    Approved,
    Rejected,
    Expired,
    Closed,
    /// Aprobada, pero no se pudo guardar.
    Failed(String),
}

struct Ask {
    view: AskView,
    /// La sesión que espera (su id en este equipo).
    session: String,
    done: watch::Sender<Option<Outcome>>,
}

/// Las preguntas en curso de este equipo, por id. Una por sesión y una por secreto.
#[derive(Default)]
pub struct Asks {
    map: std::sync::Mutex<HashMap<String, Ask>>,
    /// Cuánto se espera; `None`: `ASK_WAIT` (las pruebas lo acortan).
    wait: std::sync::Mutex<Option<Duration>>,
}

/// Lo que se lleva quien contesta.
pub struct Taken {
    pub view: AskView,
    done: watch::Sender<Option<Outcome>>,
}

impl Taken {
    pub fn finish(self, outcome: Outcome) {
        let _ = self.done.send(Some(outcome));
    }
}

/// La sesión que espera; al soltarlo (también si se corta su petición), la pregunta se quita.
pub struct Waiter<'a> {
    asks: &'a Asks,
    id: String,
    deadline: tokio::time::Instant,
    rx: watch::Receiver<Option<Outcome>>,
}

impl Asks {
    pub fn set_wait(&self, d: Duration) {
        *self.wait.lock().expect("espera") = Some(d);
    }

    fn wait_for(&self) -> Duration {
        self.wait.lock().expect("espera").unwrap_or(ASK_WAIT)
    }

    /// Abre una pregunta (`view` sin `id`, `since` ni `until`: los pone aquí).
    fn open(&self, mut view: AskView, session: &str, now: u64) -> Result<Waiter<'_>, Fail> {
        let wait = self.wait_for();
        let mut map = self.map.lock().expect("preguntas de navegador");
        if map.values().any(|a| a.session == session) {
            return Err(fail(StatusCode::CONFLICT, BUSY_SESSION));
        }
        if map.values().any(|a| a.view.name == view.name) {
            return Err(fail(
                StatusCode::CONFLICT,
                BUSY_NAME.replacen("{}", &view.name, 1),
            ));
        }
        view.id = crate::registry::new_id();
        view.since = now;
        view.until = now + wait.as_millis() as u64;
        let (done, rx) = watch::channel(None);
        let id = view.id.clone();
        map.insert(
            id.clone(),
            Ask {
                view,
                session: session.to_owned(),
                done,
            },
        );
        Ok(Waiter {
            asks: self,
            id,
            deadline: tokio::time::Instant::now() + wait,
            rx,
        })
    }

    pub fn view_for(&self, session: &str) -> Option<AskView> {
        let map = self.map.lock().expect("preguntas de navegador");
        map.values()
            .find(|a| a.session == session)
            .map(|a| a.view.clone())
    }

    /// La pregunta `id` de la sesión `session`, sin quitarla.
    pub fn peek(&self, id: &str, session: &str) -> Option<AskView> {
        let map = self.map.lock().expect("preguntas de navegador");
        map.get(id)
            .filter(|a| a.session == session)
            .map(|a| a.view.clone())
    }

    /// Para contestarla: sale de la lista (la primera respuesta es la que vale).
    pub fn take(&self, id: &str, session: &str) -> Option<Taken> {
        let mut map = self.map.lock().expect("preguntas de navegador");
        if map.get(id).is_none_or(|a| a.session != session) {
            return None;
        }
        let a = map.remove(id)?;
        Some(Taken {
            view: a.view,
            done: a.done,
        })
    }

    /// La sesión se cerró: su pregunta, fuera.
    pub fn cancel_session(&self, session: &str) -> bool {
        let mut map = self.map.lock().expect("preguntas de navegador");
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, a)| a.session == session)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            if let Some(a) = map.remove(id) {
                let _ = a.done.send(Some(Outcome::Closed));
            }
        }
        !ids.is_empty()
    }

    fn remove(&self, id: &str) -> bool {
        self.map
            .lock()
            .expect("preguntas de navegador")
            .remove(id)
            .is_some()
    }
}

impl Waiter<'_> {
    async fn wait(&mut self) -> Outcome {
        let rx = &mut self.rx;
        let got = tokio::time::timeout_at(self.deadline, async {
            rx.wait_for(Option::is_some).await.map(|o| o.clone())
        })
        .await;
        match got {
            Ok(Ok(Some(o))) => o,
            Ok(_) => Outcome::Closed,
            Err(_) => {
                if self.asks.remove(&self.id) {
                    return Outcome::Expired;
                }
                // Ya la cogió alguien y la está guardando: se le espera un poco.
                let rx = &mut self.rx;
                match tokio::time::timeout(Duration::from_secs(60), async {
                    rx.wait_for(Option::is_some).await.map(|o| o.clone())
                })
                .await
                {
                    Ok(Ok(Some(o))) => o,
                    _ => Outcome::Closed,
                }
            }
        }
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.asks.remove(&self.id);
    }
}

// ---------- `fill_secret` ----------

/// Lo que manda la sesión. Sin `Debug` (no lleva el valor, pero no hace falta).
struct FillArgs {
    /// `{tabId, ref | coordinate}`: tal cual a la extensión.
    place: Value,
    name: String,
}

fn fill_args(input: &Value) -> Result<FillArgs, Fail> {
    let bad = |m: &str| Err(fail(StatusCode::BAD_REQUEST, m.to_owned()));
    let Some(tab) = input.get("tabId").filter(|t| t.is_u64() || t.is_i64()) else {
        return bad("falta tabId");
    };
    let name = input.get("secret").and_then(Value::as_str).unwrap_or("");
    if !valid_name(name) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!("nombre de secreto no válido: {name:?} (a-z, 0-9, «_» o «-»; hasta 64)"),
        ));
    }
    let mut place = json!({"tabId": tab});
    match (input.get("ref"), input.get("coordinate")) {
        (Some(Value::String(r)), None) if !r.is_empty() => place["ref"] = r.clone().into(),
        (None, Some(c))
            if c.as_array()
                .is_some_and(|a| a.len() == 2 && a.iter().all(Value::is_number)) =>
        {
            place["coordinate"] = c.clone();
        }
        _ => return bad("hace falta ref o coordinate (uno de los dos)"),
    }
    Ok(FillArgs {
        place,
        name: name.to_owned(),
    })
}

/// Cuándo (ms) se emparejó el navegador `id` de este equipo y su identidad (`identity_of` de
/// su clave estática).
pub fn pairing(st: &AppState, id: &str) -> Option<(u64, String)> {
    let phones = st.phones.lock().expect("teléfonos");
    let p = phones.list().iter().find(|p| p.id == id)?;
    Some((p.added.saturating_mul(1000), identity_of(&p.key)?))
}

/// Lo que se sabe del navegador al que se va a sellar.
struct Seen {
    /// La clave de su conexión de ahora.
    key: SecretKey,
    /// Cuándo se emparejó (ms).
    paired: u64,
    /// La huella de su clave estática.
    identity: String,
}

/// La clave de la conexión del navegador, cuándo se emparejó y su identidad: lo de aquí, o lo
/// que diga su equipo.
async fn key_of(st: &AppState, target: &Listed) -> Result<Seen, Fail> {
    if target.machine_key == st.group.own_key {
        let gone = || {
            fail(
                StatusCode::CONFLICT,
                format!("el navegador {} no está conectado", target.id),
            )
        };
        return match st.browsers.secret_key(&target.id) {
            Some(Some(key)) => {
                let (paired, identity) = pairing(st, &target.id).ok_or_else(gone)?;
                Ok(Seen {
                    key,
                    paired,
                    identity,
                })
            }
            Some(None) => Err(fail(StatusCode::CONFLICT, NO_SUPPORT)),
            None => Err(gone()),
        };
    }
    let me = crate::mcp_api::Machine::of(st);
    let Some(m) = me.others.iter().find(|m| m.key == target.machine_key) else {
        return Err(fail(
            StatusCode::NOT_FOUND,
            "el equipo de ese navegador ya no está en el grupo",
        ));
    };
    match st
        .peer_member(m, "browser_secret_key", json!({"browser_id": target.id}))
        .await
    {
        Ok(v) => {
            let paired = v.get("paired_at").and_then(Value::as_u64).unwrap_or(0);
            let identity = v
                .get("identity")
                .and_then(Value::as_str)
                .filter(|i| B64U.decode(i).is_ok_and(|raw| raw.len() == 32));
            match (SecretKey::parse(&v), identity) {
                (Some(key), Some(identity)) => Ok(Seen {
                    key,
                    paired,
                    identity: identity.to_owned(),
                }),
                _ => Err(fail(StatusCode::BAD_GATEWAY, NO_SUPPORT)),
            }
        }
        // Un nido de antes no conoce el método.
        Err((400, _)) => Err(fail(StatusCode::CONFLICT, OLD_PEER)),
        Err(e) => Err(crate::mcp_api::peer_fail(e)),
    }
}

/// `fill_secret` de una sesión: el campo, la pregunta si hace falta, el sobre y la escritura.
/// Devuelve el `tool_result` para la sesión, sin el valor.
pub async fn fill(
    st: &Arc<AppState>,
    target: &Listed,
    session: &crate::registry::Session,
    input: Value,
    cancel: &Notify,
) -> CallResult {
    let args = fill_args(&input)?;
    // Primero la clave: con una extensión que no admite secretos, ni se pregunta.
    let seen = key_of(st, target).await?;
    let found = crate::browser::call_on(
        st,
        target,
        session,
        "secret_target",
        args.place.clone(),
        cancel,
    )
    .await?;
    let field = match parse_target(&found) {
        Ok(t) => t,
        Err(r) => return Ok(r),
    };
    let spot = Spot {
        browser: target.id.clone(),
        machine: target.machine_key.clone(),
        identity: seen.identity,
        origin: field.origin.clone(),
        top_origin: field.top_origin.clone(),
        kind: field.kind,
    };
    let (standing, first) = {
        let (st, name, spot) = (st.clone(), args.name.clone(), spot.clone());
        tokio::task::spawn_blocking(move || {
            let standing = st.browser_secrets.standing(&name, &spot)?;
            io::Result::Ok((standing, !st.browser_secrets.has_approved(&spot)))
        })
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if standing != Standing::Approved {
        let ask = Asking {
            name: &args.name,
            field: &field,
            spot: &spot,
            standing,
            paired: seen.paired,
            first,
        };
        ask_user(st, target, session, ask, cancel).await?;
    }
    write(st, target, session, &args, &spot, cancel).await
}

/// Qué se pregunta.
struct Asking<'a> {
    name: &'a str,
    field: &'a Target,
    spot: &'a Spot,
    standing: Standing,
    /// Cuándo se emparejó el navegador (ms).
    paired: u64,
    /// Ese navegador aún no ha recibido ningún secreto aprobado.
    first: bool,
}

/// Pregunta al usuario y espera; `Ok` si aprobó (y ya está guardado).
async fn ask_user(
    st: &Arc<AppState>,
    target: &Listed,
    session: &crate::registry::Session,
    ask: Asking<'_>,
    cancel: &Notify,
) -> Result<(), Fail> {
    let Asking {
        name,
        field,
        spot,
        standing,
        paired,
        first,
    } = ask;
    if !st.has_devices() {
        return Err(fail(StatusCode::CONFLICT, NO_DEVICES));
    }
    let host = <AppState as crate::e2e::Host>::host_name(st);
    let view = AskView {
        id: String::new(),
        name: name.to_owned(),
        new: standing == Standing::Missing,
        url: field.url.clone(),
        origin: field.origin.clone(),
        top_url: (field.top_origin != field.origin).then(|| field.top_url.clone()),
        title: field.title.clone(),
        field: FieldView {
            kind: field.kind,
            label: field.label.clone(),
        },
        browser: BrowserView {
            id: target.id.clone(),
            name: target.name.clone(),
            machine: target.machine.clone(),
            paired_at: paired,
        },
        first,
        session: WhoView {
            id: session.id.clone(),
            name: session.name.clone(),
            machine: host,
        },
        since: 0,
        until: 0,
        spot: spot.clone(),
    };
    let now = crate::registry::now_ms();
    let mut waiter = st.browser_asks.open(view, &session.id, now)?;
    st.browser_secret_push(&session.id, name, &field.origin)
        .await;
    let outcome = tokio::select! {
        o = waiter.wait() => o,
        _ = cancel.notified() => Outcome::Closed,
    };
    drop(waiter);
    st.refresh.notify_one();
    match outcome {
        Outcome::Approved => Ok(()),
        Outcome::Rejected => Err(fail(
            StatusCode::FORBIDDEN,
            REJECTED
                .replacen("{}", name, 1)
                .replacen("{}", &field.origin, 1),
        )),
        Outcome::Expired => Err(fail(StatusCode::REQUEST_TIMEOUT, EXPIRED)),
        Outcome::Closed => Err(fail(StatusCode::CONFLICT, CLOSED)),
        Outcome::Failed(e) => Err(fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("no se pudo guardar el secreto: {e}"),
        )),
    }
}

/// Sella y escribe; con `secret_key_stale`, otra vez (una) con la clave de ahora.
async fn write(
    st: &Arc<AppState>,
    target: &Listed,
    session: &crate::registry::Session,
    args: &FillArgs,
    spot: &Spot,
    cancel: &Notify,
) -> CallResult {
    let value = {
        let (st, name, at) = (st.clone(), args.name.clone(), spot.clone());
        tokio::task::spawn_blocking(move || st.browser_secrets.value_for(&name, &at))
            .await
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    let Some(value) = value else {
        return Err(fail(StatusCode::GONE, GONE.replacen("{}", &args.name, 1)));
    };
    let plain = plaintext(&args.name, &value, &spot.origin, spot.kind);
    drop(value);
    for attempt in 0..2 {
        let Seen { key, identity, .. } = key_of(st, target).await?;
        // Se reemparejó entre la aprobación y ahora: lo aprobado era el de antes.
        if identity != spot.identity {
            return Err(fail(StatusCode::CONFLICT, CHANGED));
        }
        let call_id = sealed_id();
        let sealed = seal(&key, &target.id, call_id, &plain);
        let mut input = args.place.clone();
        input["secret"] = args.name.clone().into();
        input["sealed"] = serde_json::to_value(&sealed).expect("sobre");
        let r = crate::browser::call_on_as(
            st,
            target,
            session,
            "fill_secret",
            input,
            cancel,
            Some(call_id),
        )
        .await?;
        if !is_error(&r) {
            return Ok(crate::browser::text_result(
                &format!(
                    "Wrote secret «{}» into the {} field of {}.",
                    args.name,
                    spot.kind.as_str(),
                    spot.origin
                ),
                false,
            ));
        }
        // Solo un código conocido: el resto del texto no llega a la sesión.
        let code = extension_code(first_text(&r));
        if attempt == 0 && code == Some("secret_key_stale") {
            continue;
        }
        let text = match code {
            Some(c) => NOT_WRITTEN.replacen("{}", c, 1),
            None => BROWSER_ERROR.to_owned(),
        };
        return Ok(crate::browser::text_result(&text, true));
    }
    unreachable!("dos intentos")
}

// ---------- La API ----------

/// Lo que manda la web o la app al contestar. Sin `Debug`: lleva el secreto.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    ask: String,
    #[serde(default)]
    approve: bool,
    #[serde(default)]
    reject: bool,
    #[serde(default)]
    value: Option<Zeroizing<String>>,
}

/// `POST /api/v1/sessions/{id}/browser-secret`: la respuesta del usuario a la pregunta `ask` de
/// la sesión `id`. Solo con el token de un teléfono o una web (alcance completo).
pub async fn api_answer(
    State(st): State<Arc<AppState>>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Cuándo (ms) se emparejó aquí el dispositivo que contesta.
    let added = crate::auth::bearer(&headers).and_then(|t| {
        st.phones
            .lock()
            .expect("teléfonos")
            .by_token(t)
            .filter(|p| p.scope.is_full())
            .map(|p| p.added.saturating_mul(1000))
    });
    let Some(added) = added else {
        return error(StatusCode::FORBIDDEN, NOT_DEVICE);
    };
    // Los errores, textos fijos: ni el de serde ni nada del valor.
    let Ok(req) = serde_json::from_slice::<Answer>(&body) else {
        return error(StatusCode::BAD_REQUEST, "petición no válida");
    };
    if req.approve == req.reject {
        return error(StatusCode::BAD_REQUEST, "petición no válida");
    }
    let s = match crate::server::find_session(&st, &id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some(view) = st.browser_asks.peek(&req.ask, &s.id) else {
        return error(StatusCode::NOT_FOUND, "ese secreto ya no espera respuesta");
    };
    // Emparejado antes de la pregunta y hace un rato: no uno que acaba de emparejar una sesión
    // para aprobarse a sí misma. Vale también para rechazar (no se distingue quién es quién).
    let old_enough =
        crate::registry::now_ms().saturating_sub(added) >= MIN_DEVICE_AGE.as_millis() as u64;
    if added >= view.since || !old_enough {
        return error(StatusCode::FORBIDDEN, TOO_NEW);
    }
    if req.approve {
        match (&req.value, view.new) {
            (None, true) => return error(StatusCode::BAD_REQUEST, "falta el valor del secreto"),
            (Some(_), false) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "el secreto ya existe: no se manda su valor",
                );
            }
            (Some(v), true) if v.trim().is_empty() => {
                return error(StatusCode::BAD_REQUEST, "el secreto está vacío");
            }
            (Some(v), true) if v.len() > MAX_VALUE => {
                return error(StatusCode::BAD_REQUEST, "el secreto pasa de 16 KB");
            }
            _ => {}
        }
    }
    let Some(taken) = st.browser_asks.take(&req.ask, &s.id) else {
        return error(StatusCode::NOT_FOUND, "ese secreto ya no espera respuesta");
    };
    st.refresh.notify_one();
    if req.reject {
        taken.finish(Outcome::Rejected);
        return Json(json!({"ok": true})).into_response();
    }
    // Se guarda en una tarea aparte: si se corta esta petición, se guarda igual.
    let saving = tokio::spawn(save(st.clone(), taken, req.value));
    match saving.await {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
            error(StatusCode::CONFLICT, EXISTS)
        }
        Ok(Err(e)) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("no se pudo guardar el secreto: {e}"),
        ),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn save(st: Arc<AppState>, taken: Taken, value: Option<Zeroizing<String>>) -> io::Result<()> {
    let v = taken.view.clone();
    let now = crate::registry::now_ms();
    let saved = tokio::task::spawn_blocking(move || {
        let at = &v.spot;
        match value {
            Some(value) => st.browser_secrets.create(&v.name, &value, at, now),
            None => match st.browser_secrets.approve(&v.name, at, now) {
                Ok(true) => Ok(()),
                Ok(false) => Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    GONE.replacen("{}", &v.name, 1),
                )),
                Err(e) => Err(e),
            },
        }
    })
    .await
    .unwrap_or_else(|e| Err(io::Error::other(e.to_string())));
    match saved {
        Ok(()) => {
            taken.finish(Outcome::Approved);
            Ok(())
        }
        Err(e) => {
            taken.finish(Outcome::Failed(e.to_string()));
            Err(e)
        }
    }
}

/// `GET /api/v1/browser-secrets`: los secretos de navegador de este equipo, sin su valor.
pub async fn api_list(State(st): State<Arc<AppState>>) -> Response {
    match tokio::task::spawn_blocking(move || st.browser_secrets.list()).await {
        Ok(list) => Json(json!({"secrets": list})).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
pub struct ForgetQuery {
    /// Solo las aprobaciones de este origen; sin él, el secreto entero.
    #[serde(default)]
    origin: Option<String>,
}

/// `DELETE /api/v1/browser-secrets/{name}[?origin=…]`: borra el secreto, o solo las
/// aprobaciones de un origen.
pub async fn api_remove(
    State(st): State<Arc<AppState>>,
    UrlPath(name): UrlPath<String>,
    Query(q): Query<ForgetQuery>,
) -> Response {
    if !valid_name(&name) {
        return error(StatusCode::BAD_REQUEST, "nombre de secreto no válido");
    }
    let r = tokio::task::spawn_blocking(move || match q.origin {
        Some(o) => st.browser_secrets.forget(&name, &o),
        None => st.browser_secrets.remove(&name),
    })
    .await;
    match r {
        Ok(Ok(true)) => Json(json!({"ok": true})).into_response(),
        Ok(Ok(false)) => error(StatusCode::NOT_FOUND, "no hay nada que quitar"),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// ¿Lleva `v` (la entrada de `browser_batch`) alguna de las herramientas internas de secretos?
pub fn mentions_internal(v: &Value) -> bool {
    match v {
        Value::Object(m) => {
            ["tool", "name", "action"].iter().any(|k| {
                matches!(
                    m.get(*k).and_then(Value::as_str),
                    Some("secret_target" | "fill_secret")
                )
            }) || m.values().any(mentions_internal)
        }
        Value::Array(a) => a.iter().any(mentions_internal),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &str) -> Vec<u8> {
        B64U.decode(s).unwrap()
    }

    /// El vector del diseño (comprobado con la WebCrypto de Node y con `cryptography` de
    /// Python).
    #[test]
    fn the_design_vector() {
        let public: [u8; 32] = b("VouwXzZ6pdm1qU3YbsqFH9msP-I0FAfEOmEnfRsX4BM")
            .try_into()
            .unwrap();
        let key = SecretKey::parse(&json!({"alg": ALG,
            "pub": "VouwXzZ6pdm1qU3YbsqFH9msP-I0FAfEOmEnfRsX4BM", "kid": "agk-v4h1Z1s"}))
        .unwrap();
        assert_eq!(key.public, public);
        let private: [u8; 32] = b("2nHgE7k5OwopvdmHLaSc1Vw5wcx-s15KOURuYVapzbU")
            .try_into()
            .unwrap();
        assert_eq!(
            x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(private)).as_bytes(),
            &public
        );
        let eph: [u8; 32] = b("gOImwJHHPNNeMDawCY1AOmgW6pjsgBh-fidLFY70rBI")
            .try_into()
            .unwrap();
        let nonce: [u8; 12] = b("pdVyK1-hqlmtKY33").try_into().unwrap();
        let plain = plaintext(
            "example-login",
            "correct horse battery staple",
            "https://login.example.com",
            Kind::Password,
        );
        assert_eq!(
            std::str::from_utf8(&plain).unwrap(),
            r#"{"v":1,"name":"example-login","value":"correct horse battery staple","origins":["https://login.example.com"],"fields":["password"]}"#
        );
        let s = seal_with(
            Zeroizing::new(eph),
            nonce,
            &key,
            "k3j9x2qa",
            4503599627370497,
            &plain,
        );
        assert_eq!(
            aad("k3j9x2qa", 4503599627370497),
            "nido-secret-v1|k3j9x2qa|4503599627370497"
        );
        assert_eq!(
            s,
            Sealed {
                kid: "agk-v4h1Z1s".into(),
                epk: "oCsus-v8LtjEE_PBbjJzjFn5yG2BxO7Txd5N4N2iCHM".into(),
                nonce: "pdVyK1-hqlmtKY33".into(),
                ct: "5kABz_iVNOTFAegQU4i85OSys8alwB7LrnVbIrD0B6IRGG0ApbnE-6JJRf4DhJCqTQceHG5kI\
                     mILyJigkZ7N3amGw9BrjQFGGFpZatRp_LleEw_6JrDQuBGrmv7ZzuHvdAWRC0Q3p-MMI4v6a52\
                     WNmrvgUAFUrWdE54GPdD2FlAOHxkRw3QJ89iL0n7DIeNARzv6"
                    .into(),
            }
        );
        // Y con uno al azar, abre con la privada.
        let s = seal(&key, "k3j9x2qa", 7, &plain);
        assert_eq!(open(&private, &s, "k3j9x2qa", 7).unwrap(), plain.as_slice());
        assert!(open(&private, &s, "k3j9x2qa", 8).is_none());
    }

    /// Abre un sobre como la extensión (para las pruebas).
    pub fn open(private: &[u8; 32], s: &Sealed, browser_id: &str, call_id: u64) -> Option<Vec<u8>> {
        let me = x25519_dalek::StaticSecret::from(*private);
        let public = x25519_dalek::PublicKey::from(&me);
        let epk: [u8; 32] = B64U.decode(&s.epk).ok()?.try_into().ok()?;
        let shared = me.diffie_hellman(&x25519_dalek::PublicKey::from(epk));
        let mut salt = epk.to_vec();
        salt.extend_from_slice(public.as_bytes());
        let mut okm = [0u8; 32];
        hkdf::Hkdf::<sha2::Sha256>::new(Some(&salt), shared.as_bytes())
            .expand(INFO, &mut okm)
            .ok()?;
        let nonce = B64U.decode(&s.nonce).ok()?;
        Aes256Gcm::new((&okm).into())
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &B64U.decode(&s.ct).ok()?,
                    aad: aad(browser_id, call_id).as_bytes(),
                },
            )
            .ok()
    }

    #[test]
    fn keys_are_checked() {
        let good = json!({"alg": ALG, "pub": "VouwXzZ6pdm1qU3YbsqFH9msP-I0FAfEOmEnfRsX4BM",
            "kid": "agk-v4h1Z1s"});
        assert!(SecretKey::parse(&good).is_some());
        for (k, v) in [
            ("alg", json!("x25519")),
            ("kid", json!("AAAAAAAAAAA")),
            ("pub", json!("AAAA")),
            ("pub", json!(1)),
        ] {
            let mut bad = good.clone();
            bad[k] = v;
            assert!(SecretKey::parse(&bad).is_none(), "{bad}");
        }
        assert_eq!(SecretKey::parse(&good).unwrap().to_json(), good);
        for _ in 0..100 {
            assert!(SEALED_IDS.contains(&sealed_id()));
        }
    }

    #[test]
    fn secret_names() {
        for ok in ["github", "a", "x_1-2", &"a".repeat(64)] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "GitHub", "a.b", "a/b", "..", "ñ", &"a".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    fn found(v: Value) -> Value {
        json!({"content": [{"type": "text", "text": v.to_string()}], "is_error": false})
    }

    #[test]
    fn a_target_is_checked() {
        let good = json!({"origin": "https://login.example.com",
            "url": "https://login.example.com/session?x=1", "top_origin": "https://www.example.com",
            "top_url": "https://www.example.com/", "title": "Entrar",
            "field": {"tag": "input", "type": "password", "kind": "password", "label": "Clave"}});
        let t = parse_target(&found(good.clone())).unwrap();
        assert_eq!(t.kind, Kind::Password);
        assert_eq!(t.top_origin, "https://www.example.com");
        assert_eq!(t.label, "Clave");
        // Sin top, el mismo.
        let mut same = good.clone();
        same.as_object_mut().unwrap().remove("top_origin");
        assert_eq!(parse_target(&found(same)).unwrap().top_origin, t.origin);
        for (path, v) in [
            ("/field/kind", Value::Null),
            ("/field/kind", json!("text")),
            ("/origin", json!("null")),
            ("/origin", json!("file://")),
            ("/origin", json!("https://login.example.com/x")),
            ("/url", json!("https://login.example.com.evil.example/")),
            ("/url", json!("https://otro.example.com/")),
        ] {
            let mut bad = good.clone();
            *bad.pointer_mut(path).unwrap() = v;
            assert!(parse_target(&found(bad.clone())).is_err(), "{bad}");
        }
        // El error de la extensión, tal cual.
        let e = json!({"content": [{"type": "text", "text": "tab not yours"}], "is_error": true});
        assert_eq!(parse_target(&e).unwrap_err(), e);
        assert!(parse_target(&json!({"content": [{"type": "text", "text": "no"}]})).is_err());
    }

    #[test]
    fn the_store_never_shows_a_value() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(&dir.path().join("secrets"));
        let o = "https://login.example.com";
        let at = |browser: &str, origin: &str, kind| Spot {
            browser: browser.into(),
            machine: "equipo-a".into(),
            identity: "id-1".into(),
            origin: origin.into(),
            top_origin: origin.into(),
            kind,
        };
        let pw = at("b1", o, Kind::Password);
        assert_eq!(s.standing("gh", &pw).unwrap(), Standing::Missing);
        assert!(!s.has_approved(&pw));
        s.create("gh", "s3cr3t", &pw, 1).unwrap();
        assert!(s.has_approved(&pw) && s.has_approved(&at("b1", "https://x", Kind::Otp)));
        assert!(!s.has_approved(&at("b2", o, Kind::Password)));
        assert_eq!(s.standing("gh", &pw).unwrap(), Standing::Approved);
        let user = at("b1", o, Kind::Username);
        assert_eq!(s.standing("gh", &user).unwrap(), Standing::NotApproved);
        // Otro navegador (o el mismo reemparejado, con otro id): sin aprobar.
        let other = at("b2", o, Kind::Password);
        assert_eq!(s.standing("gh", &other).unwrap(), Standing::NotApproved);
        // Y cada uno de los demás campos de la aprobación cuenta.
        let changed = [
            Spot {
                machine: "equipo-b".into(),
                ..pw.clone()
            },
            Spot {
                identity: "id-2".into(),
                ..pw.clone()
            },
            Spot {
                top_origin: "https://www.example.com".into(),
                ..pw.clone()
            },
            Spot {
                origin: "https://b.example.com".into(),
                ..pw.clone()
            },
        ];
        for c in &changed {
            assert_eq!(s.standing("gh", c).unwrap(), Standing::NotApproved, "{c:?}");
            assert!(s.value_for("gh", c).unwrap().is_none());
        }
        // Con otro equipo u otra identidad, para `first` es otro navegador.
        assert!(!s.has_approved(&changed[0]) && !s.has_approved(&changed[1]));
        assert!(s.has_approved(&changed[2]) && s.has_approved(&changed[3]));
        assert!(s.value_for("gh", &other).unwrap().is_none());
        assert!(s.value_for("gh", &user).unwrap().is_none());
        assert_eq!(s.value_for("gh", &pw).unwrap().unwrap().as_str(), "s3cr3t");
        // Creado por otro mientras: error, y se queda el valor de antes sin aprobar nada.
        let e = s.create("gh", "otro", &user, 2).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert!(!e.to_string().contains("otro"));
        assert_eq!(s.standing("gh", &user).unwrap(), Standing::NotApproved);
        assert!(s.approve("gh", &user, 2).unwrap());
        assert_eq!(
            s.value_for("gh", &user).unwrap().unwrap().as_str(),
            "s3cr3t"
        );
        assert!(
            s.approve("gh", &at("b2", "https://b.example.com", Kind::Otp), 3)
                .unwrap()
        );
        assert!(s.approve("gh", &other, 3).unwrap());
        assert!(!s.approve("nada", &pw, 3).unwrap());
        let list = serde_json::to_string(&s.list()).unwrap();
        assert!(!list.contains("s3cr3t"), "{list}");
        assert_eq!(s.list()[0].approvals.len(), 4);
        // `forget`: ese origen, en todos los navegadores y tipos.
        assert!(s.forget("gh", o).unwrap());
        assert!(!s.forget("gh", o).unwrap());
        assert_eq!(s.list()[0].approvals.len(), 1);
        assert_eq!(s.list()[0].approvals[0].browser, "b2");
        // Un temporal viejo de una escritura cortada (lleva el valor): fuera al escribir.
        let tmp = dir.path().join("secrets/navegador/.gh.json.1~tmp");
        std::fs::write(&tmp, "s3cr3t").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        std::fs::File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(crate::secrets::is_tmp(".gh.json.1~tmp"));
        s.list();
        assert!(!tmp.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir.path().join("secrets/navegador")), 0o700);
            assert_eq!(mode(&dir.path().join("secrets/navegador/gh.json")), 0o600);
        }
        assert!(s.remove("gh").unwrap());
        assert!(!s.remove("gh").unwrap());
        assert!(s.list().is_empty());
        assert!(s.remove("../x").is_err());
    }

    /// De lo que cuenta la extensión al fallar `fill_secret`, solo un código conocido.
    #[test]
    fn only_known_extension_codes_pass() {
        assert_eq!(extension_code("tab_tainted"), Some("tab_tainted"));
        assert_eq!(
            extension_code("secret_key_stale: kid abc"),
            Some("secret_key_stale")
        );
        assert_eq!(extension_code("replayed_id 42"), Some("replayed_id"));
        assert_eq!(extension_code("tab_taintedX"), None);
        assert_eq!(extension_code("hunter2 is not a field"), None);
        assert_eq!(extension_code(""), None);
    }

    #[test]
    fn a_browser_identity_is_the_hash_of_its_static_key() {
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let id = identity_of(&key).unwrap();
        assert_eq!(
            B64U.decode(&id).unwrap(),
            sha2::Sha256::digest([7u8; 32]).to_vec()
        );
        assert!(identity_of("no es base64!").is_none());
    }

    #[test]
    fn internal_tools_are_found_inside_a_batch() {
        assert!(mentions_internal(
            &json!({"actions": [{"tool": "navigate"}, {"tool": "secret_target"}]})
        ));
        assert!(mentions_internal(&json!([{"name": "fill_secret"}])));
        assert!(!mentions_internal(
            &json!({"actions": [{"tool": "navigate"}]})
        ));
    }
}
