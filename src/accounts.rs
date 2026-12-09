//! Las cuentas de Claude de este equipo: cuál usa Claude ahora, cambiar de una a otra, entrar en
//! una nueva (o volver a entrar) y lo que lleva gastado cada una.
//!
//! - Cada cuenta guardada tiene su credencial (`<data>/accounts/<n>.json`, solo para el usuario) y
//!   su identidad (`<data>/accounts.json`, sin secretos). La de la cuenta activa la lleva Claude
//!   (ver `claude_store`): mientras está activa, la nuestra no se toca ni se renueva (renovarla
//!   cambiaría el token que usan los Claude abiertos); al cambiar a otra, se guarda la suya.
//! - El uso se pregunta a Anthropic poco (la API admite muy pocas peticiones por hora): la activa
//!   cada pocos minutos y las demás menos; tras un «demasiadas peticiones», se espera más.
//! - La primera vez se traen las cuentas de cswap (claude-swap), si lo hay, con sus números.
//! - Cambio automático (por equipo, apagado de entrada; ver [`auto_decision`]):
//!   - pasa a otra cuenta cuando la activa llega al [`AUTO_PCT`] (de su ventana de 5 h, de la
//!     semanal o de la de un modelo), cuando a su ritmo llegaría antes de la próxima medida (que
//!     cerca del límite es más a menudo, ver [`next_check`]) o cuando una sesión se queda parada
//!     por el límite ([`Accounts::limit_seen`]);
//!   - elige la que antes reinicia su semana, y pasa por adelantado a una que la reinicia pronto
//!     con mucho sin gastar (lo que no se gasta se pierde);
//!   - arranca la ventana de 5 h de cada cuenta en cuanto se reinicia, con un mensaje mínimo
//!     ([`oauth::prime`]): así se reinicia antes y la cuenta tiene uso libre antes.
//!
//! A la web y a la app solo salen identidad y uso; nunca tokens.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, Notify};

use crate::claude_store::{Live, write_atomic};
use crate::oauth::{self, PrimeError, RefreshError, Usage, UsageError};

/// Cada cuánto se mira el uso de la cuenta activa, y el de las demás.
const ACTIVE_EVERY: Duration = Duration::from_secs(180);
const OTHERS_EVERY: Duration = Duration::from_secs(600);
/// Tras un «demasiadas peticiones»: al menos esto, y el doble cada vez hasta el máximo.
const AFTER_429: Duration = Duration::from_secs(360);
const AFTER_429_MAX: Duration = Duration::from_secs(1800);
/// Una pasada (medir lo que toque y decidir) al menos cada esto.
const PASS_EVERY: Duration = Duration::from_secs(30);
/// Durante [`AFTER_429_FOR`] tras el último «demasiadas peticiones» de una cuenta, no se mide
/// más a menudo que esto aunque la medida siguiente salga bien (si no, cerca del límite se
/// volvería a preguntar cada 30 s y a por otro 429).
const AFTER_429_FLOOR: Duration = Duration::from_secs(90);
const AFTER_429_FOR: Duration = Duration::from_secs(3600);
/// Tras otro error (red…).
const AFTER_ERROR: Duration = Duration::from_secs(120);
/// Un dato más viejo que esto se enseña como «último bueno», no como el de ahora.
const FRESH_S: u64 = 20 * 60;
/// Renovar el token si caduca antes de esto.
const EXPIRY_MARGIN_MS: u64 = 5 * 60 * 1000;
/// Un inicio de sesión a medias vale esto.
const LOGIN_TTL: Duration = Duration::from_secs(15 * 60);
/// El cambio automático pasa de cuenta desde este uso (de la ventana de 5 h, de la semanal o de
/// la semanal de un modelo).
pub const AUTO_PCT: f64 = 99.0;
/// Una cuenta a la que no se pudo cambiar no se vuelve a probar hasta pasado esto.
const AUTO_RETRY: Duration = Duration::from_secs(600);
/// Desde este uso, la cuenta activa se mide más a menudo (ver [`next_check`]).
const NEAR_PCT: f64 = 80.0;
/// Sin ritmo conocido: entre [`NEAR_PCT`] y esto, cada [`NEAR_EVERY`]; desde aquí, cada
/// [`NEAR_LATE_EVERY`].
const NEAR_LATE_PCT: f64 = 90.0;
const NEAR_EVERY: Duration = Duration::from_secs(90);
const NEAR_LATE_EVERY: Duration = Duration::from_secs(45);
/// Lo más a menudo que se mide una cuenta (la API admite pocas peticiones por hora).
const MEASURE_MIN: Duration = Duration::from_secs(30);
/// Un aviso de límite de una sesión más viejo que esto no dice nada de ahora (ms).
const NOTICE_MAX_AGE_MS: u64 = 2 * 60 * 1000;
/// Un aviso de límite de hasta esto después de un cambio es aún de la cuenta de antes (una
/// petición que ya había salido con ella), no de la nueva (ms).
const SWITCH_SETTLE_MS: u64 = 10 * 1000;
/// Antes de pasar a una cuenta cuya última medida es más vieja que esto, se mide (segundos).
const STALE_S: f64 = 2.0 * 600.0;
/// Una cuenta que se quedó sin uso (lo vio una sesión) no se vuelve a elegir hasta su próximo
/// reinicio, como mucho esto; sin reinicio conocido, [`EXHAUSTED_UNKNOWN_S`].
const EXHAUSTED_MAX_S: f64 = 5.0 * 3600.0;
const EXHAUSTED_UNKNOWN_S: f64 = 3600.0;
/// Otra cuenta que reinicia su semana antes de esto y aún tiene al menos [`LEFT_MIN`] por gastar
/// lo perdería: se pasa a ella por adelantado (ver [`auto_decision`]).
const EXPIRING_S: f64 = 24.0 * 3600.0;
const LEFT_MIN: f64 = 20.0;
/// Lo mismo con la ventana de 5 h: otra cuenta cuya ventana se reinicia antes de esto (y antes
/// que la de la activa) con al menos [`LEFT_5H_MIN`] por gastar lo perdería.
const EXPIRING_5H_S: f64 = 3600.0;
const LEFT_5H_MIN: f64 = 10.0;
/// Un cambio por adelantado como mucho cada esto (desde el último cambio, a mano o solo).
const EXPIRING_EVERY: Duration = Duration::from_secs(30 * 60);
/// Tras mandar (o no poder mandar) el mensaje que arranca la ventana de 5 h de una cuenta, no se
/// vuelve a probar con ella hasta pasado esto.
const PRIME_RETRY: Duration = Duration::from_secs(600);
/// Con la ventana de 5 h arrancada según las cabeceras del arranque, no se vuelve a probar hasta
/// esto después de su reinicio (segundos).
const PRIME_AFTER_RESET_S: f64 = 60.0;
/// Si arrancó se ve en la primera medida normal de la cuenta desde esto después del mensaje (s).
const PRIME_CHECK_AFTER_S: u64 = 60;
/// Una comprobación del arranque sin medida posterior se olvida pasado esto (segundos).
const PRIME_CHECK_S: u64 = 2 * 3600;
/// Tras un arranque que no cuenta (o que Anthropic rechaza), la cuenta no se vuelve a probar
/// hasta esto después: así cada fallo es de una ventana distinta.
const PRIME_FAILED_RETRY: Duration = Duration::from_secs(5 * 3600);
/// Tantos fallos seguidos (en ventanas distintas) apagan el arranque de una cuenta durante
/// [`PRIME_OFF_S`]; si les pasa a [`PRIME_OFF_ACCOUNTS`] cuentas, el de todas.
const PRIME_FAILS_MAX: u32 = 3;
const PRIME_OFF_ACCOUNTS: usize = 2;
const PRIME_OFF_S: u64 = 24 * 3600;
/// Un token guardado que sigue sin valer tras renovarlo no se vuelve a renovar para el arranque
/// hasta pasado esto (lo arregla su medida, o volver a entrar).
const PRIME_DEAD_TOKEN: Duration = Duration::from_secs(6 * 3600);

fn now_s() -> u64 {
    oauth::now_ms() / 1000
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Saved {
    number: u32,
    email: String,
    uuid: String,
    #[serde(default)]
    org_uuid: Option<String>,
    #[serde(default)]
    organization: Option<String>,
    #[serde(default)]
    alias: Option<String>,
    /// `oauthAccount` para `~/.claude.json`.
    #[serde(default)]
    identity: Value,
    /// Hay que volver a entrar: la sesión guardada ya no vale.
    #[serde(default)]
    relogin: bool,
    #[serde(default)]
    usage: Option<Usage>,
    /// Cuándo se midió `usage` (segundos desde 1970).
    #[serde(default)]
    usage_at: Option<u64>,
}

impl Saved {
    fn is(&self, uuid: &str, org: Option<&str>) -> bool {
        self.uuid == uuid
            && (org.is_none() || self.org_uuid.is_none() || self.org_uuid.as_deref() == org)
    }

    fn reference(&self) -> AccountRef {
        AccountRef {
            number: self.number,
            email: Some(self.email.clone()),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedFile {
    accounts: Vec<Saved>,
    /// Ya se miró si había cuentas de cswap que traer.
    #[serde(default)]
    cswap_imported: bool,
    /// Cambio automático de cuenta (ver [`auto_decision`]).
    #[serde(default)]
    auto_switch: bool,
    /// Cuentas con las que Anthropic no cuenta el mensaje que arranca la ventana de 5 h: hasta
    /// cuándo no se prueba con ellas (segundos desde 1970). Se borra al apagar y encender el
    /// cambio automático. (El `prime_unsupported` de antes ya no se lee.)
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    prime_off: HashMap<u32, u64>,
    /// Lo mismo para todas, si les pasa a varias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prime_off_all: Option<u64>,
}

/// Una cuenta, como la ven la web y la app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub number: u32,
    pub email: Option<String>,
    pub alias: Option<String>,
    pub organization: Option<String>,
    pub active: bool,
    pub disabled: bool,
    /// `ok`, `relogin_required` (hay que volver a entrar), `unavailable` (sin dato reciente).
    pub status: Option<String>,
    pub usage: Option<Usage>,
    pub age_s: Option<f64>,
    /// La última medida, cuando `usage` falta porque es vieja.
    pub last_good: Option<Usage>,
    pub last_good_age_s: Option<f64>,
    /// Por qué falló la última medida (si falló).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// Lo que se manda a la web.
#[derive(Debug, Clone, Default, Serialize)]
pub struct View {
    pub accounts: Vec<Account>,
    /// Segundos desde la medida de la cuenta activa.
    pub age_s: Option<u64>,
    pub error: Option<String>,
    /// Siempre: nido ya no necesita cswap (se queda para la web y la app de antes).
    pub installed: bool,
    /// Cambio automático de cuenta, y desde qué uso.
    pub auto_switch: bool,
    pub auto_pct: f64,
    /// El último cambio automático (si lo ha habido desde que arrancó nido).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_auto: Option<AutoSwitch>,
}

/// Un cambio automático de cuenta: cuándo (segundos desde 1970), de cuál a cuál y por qué:
/// `limit` (llegó al límite), `ahead` (a su ritmo llegaría antes de la siguiente medida), `seen`
/// (una sesión se quedó parada por el límite) o `expiring` (otra cuenta pierde pronto lo que no
/// ha gastado de su semana).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutoSwitch {
    pub at: u64,
    pub from: u32,
    pub to: u32,
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountRef {
    pub number: u32,
    #[serde(default)]
    pub email: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Switched {
    pub switched: bool,
    pub from: Option<AccountRef>,
    pub to: Option<AccountRef>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Lo que devuelve acabar de entrar.
#[derive(Debug, Clone, Serialize)]
pub struct LoggedIn {
    pub number: u32,
    pub email: String,
    /// Cuenta nueva (si no, se ha vuelto a entrar en una que ya estaba).
    pub new: bool,
    /// Es la que usa Claude ahora.
    pub active: bool,
}

/// Número, correo o alias. Nunca empieza por `-`.
pub fn valid_target(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 254
        && !t.starts_with('-')
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._+-".contains(&b))
}

struct Pending {
    verifier: String,
    at: Instant,
}

#[derive(Default)]
struct Timing {
    next: HashMap<u32, Instant>,
    /// Espera tras el último «demasiadas peticiones» de cada cuenta.
    backoff: HashMap<u32, Duration>,
    /// La última medida falló (y por qué), para enseñarlo.
    failing: HashMap<u32, String>,
    /// Cuentas a las que el cambio automático no pudo pasar, hasta cuándo no probarlas.
    auto_skip: HashMap<u32, Instant>,
    /// Ya se dijo que no queda ninguna cuenta a la que pasar (para no repetirlo cada pasada).
    auto_stuck: bool,
    /// Las dos últimas medidas de cada cuenta (cuándo, en segundos, y lo más gastado), para
    /// saber a qué ritmo gasta.
    samples: HashMap<u32, Vec<(f64, f64)>>,
    /// Cuándo pidió Anthropic esperar por última vez con cada cuenta (ver [`AFTER_429_FLOOR`]).
    last_429: HashMap<u32, Instant>,
    /// Una sesión se ha quedado parada por el límite (la hora del aviso, ms): la activa está
    /// agotada (lo mira la siguiente pasada).
    limit_seen: Option<u64>,
    /// Cuándo se cambió de cuenta por última vez (a mano o solo), como `Instant` y en ms desde
    /// 1970 (para compararlo con la hora de los avisos).
    switched_at: Option<Instant>,
    switched_ms: Option<u64>,
    /// El cambio (`switched_ms`) tras el que ya se retomaron las sesiones por un aviso de la
    /// cuenta de antes: una vez por cambio.
    resumed_for: Option<u64>,
    /// Cuándo se retomaron por última vez las sesiones paradas tras un cambio (ms desde 1970):
    /// un aviso posterior ya es de la cuenta nueva, aunque caiga en los [`SWITCH_SETTLE_MS`].
    resumed_ms: Option<u64>,
    /// Cuentas que se quedaron sin uso según una sesión, hasta cuándo (segundos desde 1970).
    exhausted: HashMap<u32, f64>,
    /// El último cambio automático, para enseñarlo.
    last_auto: Option<AutoSwitch>,
    /// Arranque de la ventana de 5 h: desde cuándo se puede volver a probar con cada cuenta.
    prime_next: HashMap<u32, Instant>,
    /// Cuentas con el mensaje de arranque mandado y sin comprobar aún, desde cuándo (segundos).
    prime_check: HashMap<u32, u64>,
    /// Cuentas con la ventana de 5 h arrancada según las cabeceras de la respuesta a su
    /// arranque: cuándo se reinicia (segundos desde 1970), aunque la API de uso aún no la enseñe.
    primed: HashMap<u32, f64>,
    /// El último fallo al arrancarla, para no repetirlo en el registro.
    prime_failing: HashMap<u32, String>,
    /// Arranques seguidos que no han contado (o que Anthropic ha rechazado), por cuenta.
    prime_fails: HashMap<u32, u32>,
}

struct Inner {
    file: SavedFile,
    timing: Timing,
}

pub struct Accounts {
    live: Live,
    /// `<data>/accounts.json`.
    file: PathBuf,
    /// `<data>/accounts/`.
    creds_dir: PathBuf,
    http: reqwest::Client,
    /// A dónde va el mensaje que arranca la ventana de 5 h (otra en las pruebas).
    prime_url: String,
    /// Todo lo que cambia cuentas o credenciales va de uno en uno.
    inner: Mutex<Inner>,
    view: std::sync::Mutex<View>,
    logins: std::sync::Mutex<HashMap<String, Pending>>,
    kick: Notify,
    /// Avisa cuando el cambio automático ha pasado de cuenta.
    auto_switched: Notify,
}

impl Accounts {
    pub fn new(home: &Path, data: &Path) -> Arc<Self> {
        let file = data.join("accounts.json");
        let saved: SavedFile = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Arc::new(Self {
            live: Live::new(home),
            file,
            creds_dir: data.join("accounts"),
            http: oauth::client(),
            prime_url: oauth::MESSAGES_URL.to_owned(),
            inner: Mutex::new(Inner {
                file: saved,
                timing: Timing::default(),
            }),
            view: std::sync::Mutex::new(View {
                installed: !disabled(),
                auto_pct: AUTO_PCT,
                ..Default::default()
            }),
            logins: Default::default(),
            kick: Notify::new(),
            auto_switched: Notify::new(),
        })
    }

    /// Mira el uso de vez en cuando, para siempre.
    pub fn spawn(self: &Arc<Self>, home: PathBuf) {
        if disabled() {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            {
                let mut inner = me.inner.lock().await;
                if !inner.file.cswap_imported {
                    let live_identity = blocking({
                        let live = me.live.clone();
                        move || live.read_identity()
                    })
                    .await;
                    let n = me.import_cswap(&mut inner, &home, live_identity.as_ref());
                    inner.file.cswap_imported = true;
                    if n > 0 {
                        eprintln!("nido: {n} cuentas de Claude traídas de cswap");
                    }
                    me.save(&inner);
                }
            }
            loop {
                me.pass().await;
                // Hasta la próxima medida que toque (cerca del límite, la activa se mide cada
                // menos de 30 s), y como mucho 30 s.
                let wait = me.until_next().await;
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = me.kick.notified() => {}
                }
            }
        });
    }

    pub fn view(&self) -> View {
        self.view.lock().expect("vista").clone()
    }

    /// Se dispara cada vez que el cambio automático pasa de cuenta.
    pub fn auto_switched(&self) -> &Notify {
        &self.auto_switched
    }

    /// Una sesión de Claude con la cuenta por defecto se ha quedado parada por el límite de uso
    /// (`at`: la hora del aviso en su transcripción, ms). Ver [`Self::note_limit`].
    pub async fn limit_seen(&self, at: u64) {
        if disabled() {
            return;
        }
        self.note_limit(at, oauth::now_ms()).await;
    }

    /// Las sesiones paradas por el límite ya se han retomado tras un cambio de cuenta: lo que
    /// avisen desde ahora es de la cuenta nueva (ver [`Self::note_limit`]).
    pub async fn resumed(&self) {
        self.inner.lock().await.timing.resumed_ms = Some(oauth::now_ms());
    }

    /// La cuenta que usa Claude ahora y si tiene cupo (ver [`quota_of`]). `None` si no se sabe
    /// cuál es, o con las cuentas apagadas. Solo lee quién es la cuenta (`~/.claude.json`), no
    /// sus credenciales (en macOS, el llavero): se llama a menudo.
    pub async fn quota(&self) -> Option<Quota> {
        if disabled() {
            return None;
        }
        let identity = self.live_identity().await;
        let inner = self.inner.lock().await;
        let active = number_of(&inner.file.accounts, identity.as_ref())?;
        quota_of(
            &inner.file.accounts,
            Some(active),
            &inner.timing.exhausted,
            now_s() as f64,
        )
    }

    /// Con el cambio automático encendido, un aviso de límite reciente (de menos de
    /// [`NOTICE_MAX_AGE_MS`]; sin hora no se sabe) da la activa por agotada, sin esperar a medirla,
    /// y se pasa a la siguiente. Si es de antes del último cambio (o de los
    /// [`SWITCH_SETTLE_MS`] siguientes, salvo que sea de después de retomar las sesiones), es de
    /// la cuenta de antes: solo se retoman las sesiones paradas (`auto_switched`), una vez por
    /// cambio.
    async fn note_limit(&self, at: u64, now: u64) {
        let mut inner = self.inner.lock().await;
        if !inner.file.auto_switch || at == 0 || now.saturating_sub(at) > NOTICE_MAX_AGE_MS {
            return;
        }
        if let Some(sw) = inner.timing.switched_ms
            && at <= sw + SWITCH_SETTLE_MS
            && !inner.timing.resumed_ms.is_some_and(|r| r >= sw && at > r)
        {
            if inner.timing.resumed_for == Some(sw) {
                return;
            }
            inner.timing.resumed_for = Some(sw);
            drop(inner);
            self.auto_switched.notify_one();
            return;
        }
        inner.timing.limit_seen = Some(at);
        drop(inner);
        self.kick.notify_one();
    }

    /// Cuánto falta para la próxima medida que toque, entre 1 s y [`PASS_EVERY`]. Las que ya
    /// tocaban y no se hicieron (una cuenta quitada…) no cuentan: no hacen dar vueltas.
    async fn until_next(&self) -> Duration {
        let inner = self.inner.lock().await;
        let now = Instant::now();
        inner
            .timing
            .next
            .values()
            .filter(|t| **t > now)
            .map(|t| t.duration_since(now))
            .min()
            .unwrap_or(PASS_EVERY)
            .clamp(Duration::from_secs(1), PASS_EVERY)
    }

    /// Enciende o apaga el cambio automático de este equipo.
    pub async fn set_auto(&self, on: bool) -> Result<View, String> {
        if disabled() {
            return Err(OFF.into());
        }
        {
            let mut inner = self.inner.lock().await;
            reset_auto(&mut inner, on);
            self.save(&inner);
        }
        let active = self.active_number().await;
        self.redraw(active).await;
        // Si ya va pasada del límite, que cambie ahora y no en la próxima medida.
        self.kick.notify_one();
        Ok(self.view())
    }

    fn save(&self, inner: &Inner) {
        let res = (|| {
            if let Some(dir) = self.file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            write_atomic(&self.file, &serde_json::to_vec_pretty(&inner.file)?)
        })();
        if let Err(e) = res {
            eprintln!("nido: no se pudo guardar {}: {e}", self.file.display());
        }
    }

    fn creds_path(&self, number: u32) -> PathBuf {
        self.creds_dir.join(format!("{number}.json"))
    }

    fn load_creds(&self, number: u32) -> Option<Value> {
        let raw = std::fs::read(self.creds_path(number)).ok()?;
        serde_json::from_slice::<Value>(&raw)
            .ok()
            .filter(Value::is_object)
    }

    fn save_creds(&self, number: u32, oauth: &Value) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.creds_dir)?;
        crate::sys::private_dir(&self.creds_dir)?;
        write_atomic(&self.creds_path(number), &serde_json::to_vec(oauth)?)
    }

    /// La cuenta que usa Claude ahora (por su identidad en `~/.claude.json`) y su credencial.
    async fn live_now(&self) -> (Option<Value>, Option<Value>) {
        let live = self.live.clone();
        blocking(move || (live.read_identity(), live.read_oauth().ok().flatten())).await
    }

    /// Quién es la cuenta de Claude ahora, sin leer sus credenciales.
    async fn live_identity(&self) -> Option<Value> {
        let live = self.live.clone();
        blocking(move || live.read_identity()).await
    }

    /// El número de la cuenta que usa Claude ahora (por usuario y organización).
    async fn active_number(&self) -> Option<u32> {
        let (identity, _) = self.live_now().await;
        number_of(&self.inner.lock().await.file.accounts, identity.as_ref())
    }

    /// Una pasada: apunta la cuenta activa si es nueva y mide las que tocan.
    async fn pass(&self) {
        let (identity, live_oauth) = self.live_now().await;
        let (active, numbers): (Option<u32>, Vec<(u32, bool)>) = {
            let mut inner = self.inner.lock().await;
            if let (Some(id), Some(_)) = (&identity, &live_oauth)
                && adopt(&mut inner.file, id).is_some_and(|(_, changed)| changed)
            {
                self.save(&inner);
            }
            let active = number_of(&inner.file.accounts, identity.as_ref());
            let now = Instant::now();
            let numbers = inner
                .file
                .accounts
                .iter()
                .map(|a| (a.number, Some(a.number) == active))
                .filter(|(n, _)| inner.timing.next.get(n).is_none_or(|t| *t <= now))
                .collect();
            (active, numbers)
        };
        for (number, is_active) in numbers {
            self.measure(number, is_active, live_oauth.as_ref()).await;
        }
        self.check_primes().await;
        self.redraw(active).await;
        // Tras un cambio, la activa es otra: lo demás, en la pasada siguiente (ya avisada).
        if !self.auto(active).await {
            self.prime_all().await;
        }
    }

    /// Arranca la ventana de 5 h de las cuentas que la tienen parada (ver [`needs_prime`]). Si
    /// ha arrancado lo dice la siguiente medida normal de cada una ([`Self::check_primes`]).
    async fn prime_all(&self) {
        let todo: Vec<u32> = {
            let inner = self.inner.lock().await;
            let now = now_s();
            let at = Instant::now();
            inner
                .file
                .accounts
                .iter()
                .filter(|a| prime_watch(&inner.file, a.number, now) && needs_prime(a, now as f64))
                .map(|a| a.number)
                .filter(|n| {
                    !inner.timing.prime_check.contains_key(n)
                        && inner.timing.prime_next.get(n).is_none_or(|t| *t <= at)
                        && inner
                            .timing
                            .primed
                            .get(n)
                            .is_none_or(|r| *r + PRIME_AFTER_RESET_S <= now as f64)
                })
                .collect()
        };
        for number in todo {
            self.prime(number).await;
        }
    }

    /// Manda el mensaje que arranca la ventana de 5 h de una cuenta (ver [`Self::prime_with`]),
    /// sabiendo antes si es la activa.
    async fn prime(&self, number: u32) -> bool {
        let (identity, live_oauth) = self.live_now().await;
        let active = {
            let inner = self.inner.lock().await;
            number_of(&inner.file.accounts, identity.as_ref()) == Some(number)
        };
        self.prime_with(number, active, live_oauth.as_ref()).await
    }

    /// Manda el mensaje que arranca la ventana de 5 h de una cuenta, con su token: si es la
    /// activa, el de Claude (`live_oauth`; como en `measure`, mientras está activa no se renueva
    /// nunca); si no, el guardado. Las cuentas no se quedan cogidas durante la petición. Un fallo
    /// no toca nada más: se vuelve a probar más tarde. Devuelve si se ha mandado.
    async fn prime_with(&self, number: u32, active: bool, live_oauth: Option<&Value>) -> bool {
        let mut token = {
            let mut inner = self.inner.lock().await;
            let Some(relogin) = inner
                .file
                .accounts
                .iter()
                .find(|a| a.number == number)
                .map(|a| a.relogin)
            else {
                return false;
            };
            if active {
                // Si va a caducar, la renueva Claude (o `measure`, si no hay ningún Claude).
                match live_oauth
                    .filter(|o| !expiring(o, 60_000))
                    .and_then(|o| o["accessToken"].as_str())
                {
                    Some(t) => t.to_owned(),
                    None => {
                        prime_later(&mut inner, number, Duration::from_secs(60));
                        return false;
                    }
                }
            } else {
                if relogin {
                    return false;
                }
                // Si entretanto ha pasado a ser la de Claude, no se renueva aquí (lo hace Claude).
                let identity = self.live_identity().await;
                if number_of(&inner.file.accounts, identity.as_ref()) == Some(number) {
                    prime_later(&mut inner, number, Duration::from_secs(60));
                    return false;
                }
                match self.fresh_token(&mut inner, number, false).await {
                    Ok(t) => t,
                    // Lo cuenta su medida.
                    Err(_) => {
                        self.save(&inner);
                        prime_later(&mut inner, number, PRIME_RETRY);
                        return false;
                    }
                }
            }
        };
        let mut retried = false;
        loop {
            let sent =
                oauth::prime_at(&self.http, &self.prime_url, &token, oauth::PRIME_MODELS).await;
            let mut inner = self.inner.lock().await;
            let (msg, wait) = match sent {
                Ok(primed) => {
                    eprintln!("{}", prime_said(number, &primed));
                    inner.timing.prime_failing.remove(&number);
                    let now = now_s();
                    match primed.five_hour_reset.filter(|r| *r > now as f64) {
                        // Las cabeceras ya dicen que ha arrancado: hasta su reinicio, nada más.
                        Some(r) => {
                            eprintln!(
                                "nido: ventana de 5 h de la cuenta {number} arrancada (se reinicia a las {})",
                                clock(r)
                            );
                            inner.timing.prime_fails.remove(&number);
                            inner.timing.prime_check.remove(&number);
                            inner.timing.primed.insert(number, r);
                            prime_later(
                                &mut inner,
                                number,
                                Duration::from_secs_f64(r + PRIME_AFTER_RESET_S - now as f64),
                            );
                        }
                        // Lo dice la medida siguiente (`check_primes`).
                        None => {
                            inner.timing.prime_check.insert(number, now);
                            prime_later(&mut inner, number, PRIME_RETRY);
                        }
                    }
                    return true;
                }
                Err(PrimeError::Unauthorized) if !active && !retried => {
                    // El token de acceso ya no vale aunque no haya caducado: renovarlo una vez,
                    // si entretanto no ha pasado a ser la de Claude (esa no se renueva).
                    retried = true;
                    let identity = self.live_identity().await;
                    if number_of(&inner.file.accounts, identity.as_ref()) == Some(number) {
                        prime_later(&mut inner, number, PRIME_RETRY);
                        return false;
                    }
                    match self.fresh_token(&mut inner, number, true).await {
                        Ok(t) => {
                            token = t;
                            continue;
                        }
                        Err(e) => {
                            self.save(&inner);
                            (e, PRIME_RETRY)
                        }
                    }
                }
                // La de Claude: la renueva Claude. Las demás: sigue sin valer tras renovarla.
                Err(PrimeError::Unauthorized) if active => {
                    ("la sesión no vale".into(), PRIME_RETRY)
                }
                Err(PrimeError::Unauthorized) => (
                    "la sesión sigue sin valer tras renovarla".into(),
                    PRIME_DEAD_TOKEN,
                ),
                Err(PrimeError::RateLimited(after)) => (
                    "Anthropic pide esperar".into(),
                    PRIME_RETRY.max(Duration::from_secs(after.unwrap_or(0))),
                ),
                Err(PrimeError::Refused(e)) => {
                    // No se arregla reintentando: cuenta como un arranque que no cuenta.
                    eprintln!(
                        "nido: Anthropic rechaza el arranque de la ventana de 5 h de la cuenta {number}: {e}"
                    );
                    let off = prime_failed(&mut inner, number, now_s());
                    self.prime_off_said(number, off);
                    self.save(&inner);
                    return false;
                }
                Err(PrimeError::Other(e)) => (e, PRIME_RETRY),
            };
            if inner.timing.prime_failing.get(&number) != Some(&msg) {
                eprintln!(
                    "nido: no se pudo arrancar la ventana de 5 h de la cuenta {number}: {msg}"
                );
            }
            inner.timing.prime_failing.insert(number, msg);
            prime_later(&mut inner, number, wait);
            return false;
        }
    }

    /// Lo que se dice en el registro tras un arranque que no cuenta.
    fn prime_off_said(&self, number: u32, off: PrimeOff) {
        match off {
            PrimeOff::Counted(n) => eprintln!(
                "nido: la ventana de 5 h de la cuenta {number} no ha arrancado ({n} de \
                 {PRIME_FAILS_MAX} seguidas): se vuelve a probar en otra ventana"
            ),
            PrimeOff::Account => eprintln!(
                "nido: Anthropic no cuenta el arranque de la ventana de 5 h de la cuenta {number}: \
                 no se prueba con ella en 24 h"
            ),
            PrimeOff::All => eprintln!(
                "nido: Anthropic no cuenta el arranque de la ventana de 5 h en varias cuentas: no \
                 se prueba con ninguna en 24 h (o hasta apagar y encender el cambio automático)"
            ),
        }
    }

    /// Con la primera medida normal de la cuenta desde [`PRIME_CHECK_AFTER_S`] después del
    /// mensaje de arranque: si la ventana de 5 h se reinicia en el futuro, ha arrancado. Si sigue
    /// parada y sin gastar, ese arranque no ha contado ([`prime_failed`]). Con algo gastado y sin
    /// fecha de reinicio no se sabe: no cuenta para nada.
    async fn check_primes(&self) {
        let mut inner = self.inner.lock().await;
        if inner.timing.prime_check.is_empty() {
            return;
        }
        let now = now_s();
        let pending: Vec<(u32, u64)> = inner
            .timing
            .prime_check
            .iter()
            .map(|(n, at)| (*n, *at))
            .collect();
        let mut changed = false;
        for (number, at) in pending {
            let Some(acc) = inner.file.accounts.iter().find(|a| a.number == number) else {
                inner.timing.prime_check.remove(&number);
                continue;
            };
            let Some((measured, u)) = acc
                .usage_at
                .zip(acc.usage.as_ref())
                .filter(|(t, _)| *t >= at + PRIME_CHECK_AFTER_S)
            else {
                // Aún sin medir después (p. ej. Anthropic pidió esperar): en otra pasada.
                if now.saturating_sub(at) > PRIME_CHECK_S {
                    inner.timing.prime_check.remove(&number);
                }
                continue;
            };
            let started = five_hour_reset(u, measured as f64);
            let used = u
                .five_hour
                .as_ref()
                .and_then(|w| w.pct)
                .is_some_and(|p| p > 0.0);
            inner.timing.prime_check.remove(&number);
            match started {
                Some(r) => {
                    inner.timing.prime_fails.remove(&number);
                    eprintln!(
                        "nido: ventana de 5 h de la cuenta {number} arrancada (se reinicia a las {})",
                        clock(r)
                    );
                }
                None if used => {}
                None => {
                    let off = prime_failed(&mut inner, number, now);
                    self.prime_off_said(number, off);
                    changed = true;
                }
            }
        }
        if changed {
            self.save(&inner);
        }
    }

    /// El cambio automático (ver [`auto_decision`]): pasa de cuenta si hace falta. Devuelve si
    /// ha cambiado. Antes de pasar a una cuenta sin medida reciente (de hace más de [`STALE_S`]),
    /// la mide (una vez por pasada; si Anthropic pidió esperar con ella, con lo que se sabe).
    async fn auto(&self, active: Option<u32>) -> bool {
        let mut measured: Vec<u32> = Vec::new();
        let (from, to, why, seen_at) = loop {
            let mut inner = self.inner.lock().await;
            if !inner.file.auto_switch {
                inner.timing.limit_seen = None;
                return false;
            }
            // Sin saber cuál es la activa, el aviso espera a la pasada siguiente (si sigue
            // siendo reciente).
            let Some(cur) = active else {
                return false;
            };
            let now_ms = oauth::now_ms();
            let seen_at = inner
                .timing
                .limit_seen
                .filter(|t| now_ms.saturating_sub(*t) <= NOTICE_MAX_AGE_MS);
            let now = (now_ms / 1000) as f64;
            let at = Instant::now();
            inner.timing.auto_skip.retain(|_, until| *until > at);
            inner.timing.exhausted.retain(|_, until| *until > now);
            let skip = skip_list(&inner.timing, now, at);
            let input = AutoInput {
                accounts: &inner.file.accounts,
                active: cur,
                skip: &skip,
                rate: rate_of(inner.timing.samples.get(&cur)),
                next: inner
                    .timing
                    .next
                    .get(&cur)
                    .map_or(Duration::ZERO, |t| t.saturating_duration_since(at)),
                seen: seen_at.is_some(),
                may_expire: inner
                    .timing
                    .switched_at
                    .is_none_or(|t| at.duration_since(t) >= EXPIRING_EVERY),
                now,
            };
            let decision = auto_decision(&input);
            if let Decision::Switch { to, .. } = decision
                && !measured.contains(&to)
            {
                let stale = inner
                    .file
                    .accounts
                    .iter()
                    .find(|a| a.number == to)
                    .is_some_and(|a| a.usage_at.is_none_or(|t| now - t as f64 > STALE_S));
                let waiting = inner.timing.backoff.contains_key(&to)
                    && inner.timing.next.get(&to).is_some_and(|t| *t > at);
                if stale && !waiting {
                    measured.push(to);
                    drop(inner);
                    self.measure(to, false, None).await;
                    continue;
                }
            }
            inner.timing.limit_seen = None;
            match decision {
                Decision::Stay => {
                    inner.timing.auto_stuck = false;
                    return false;
                }
                Decision::Stuck(why) => {
                    if !inner.timing.auto_stuck {
                        match why {
                            Why::Seen => eprintln!(
                                "nido: la cuenta {cur} se ha quedado sin uso y no queda ninguna otra a la que pasar"
                            ),
                            Why::Limit { pct } | Why::Ahead { pct, .. } => eprintln!(
                                "nido: la cuenta {cur} va al {pct:.0} % y no queda ninguna otra a la que pasar"
                            ),
                            // No se da: sin cuenta que caduque, no hay cambio.
                            Why::Expiring { .. } | Why::Expiring5h { .. } => {}
                        }
                        inner.timing.auto_stuck = true;
                    }
                    return false;
                }
                Decision::Switch { to, why } => {
                    inner.timing.auto_stuck = false;
                    break (cur, to, why, seen_at);
                }
            }
        };
        match self.switch(&to.to_string()).await {
            Ok(r) if r.switched => {
                match why {
                    Why::Limit { pct } => {
                        eprintln!(
                            "nido: la cuenta {from} va al {pct:.0} %: cambio automático a la {to}"
                        )
                    }
                    Why::Ahead { pct, secs } => eprintln!(
                        "nido: la cuenta {from} va al {pct:.0} % y a su ritmo se acabaría en {secs:.0} s: \
                         cambio automático a la {to}"
                    ),
                    Why::Seen => eprintln!(
                        "nido: una sesión se ha quedado parada por el límite de la cuenta {from}: \
                         cambio automático a la {to}"
                    ),
                    Why::Expiring { resets_at, left } => eprintln!(
                        "nido: cambio a la cuenta {to}, que reinicia su semana a las {}, con un \
                         {left:.0} % sin gastar",
                        clock(resets_at)
                    ),
                    Why::Expiring5h { resets_at, left } => eprintln!(
                        "nido: cambio a la cuenta {to}, cuya ventana de 5 h se reinicia a las {} \
                         con un {left:.0} % sin gastar",
                        clock(resets_at)
                    ),
                }
                {
                    let mut inner = self.inner.lock().await;
                    let Inner { file, timing } = &mut *inner;
                    after_switch(timing, &file.accounts, from, to, why, now_s());
                }
                self.redraw(Some(to)).await;
                self.auto_switched.notify_one();
                true
            }
            Ok(_) => false,
            Err(e) => {
                eprintln!("nido: el cambio automático no pudo pasar a la cuenta {to}: {e}");
                let mut inner = self.inner.lock().await;
                inner
                    .timing
                    .auto_skip
                    .insert(to, Instant::now() + AUTO_RETRY);
                // El aviso de una sesión parada no se repite: que la pasada siguiente pruebe
                // con otra cuenta.
                if why == Why::Seen {
                    inner.timing.limit_seen = seen_at;
                    drop(inner);
                    self.kick.notify_one();
                }
                false
            }
        }
    }

    /// Mide el uso de una cuenta (renovando antes su token si es de las guardadas).
    async fn measure(&self, number: u32, active: bool, live_oauth: Option<&Value>) {
        let mut inner = self.inner.lock().await;
        let Some(acc) = inner
            .file
            .accounts
            .iter()
            .find(|a| a.number == number)
            .cloned()
        else {
            return;
        };
        // Si se reinició nido, no volver a preguntar lo que ya se sabe.
        if let (false, Some(at)) = (inner.timing.next.contains_key(&number), acc.usage_at) {
            let every = every_for(&inner, number, active, now_s() as f64, Instant::now());
            let age = Duration::from_secs(now_s().saturating_sub(at));
            if age < every {
                inner
                    .timing
                    .next
                    .insert(number, Instant::now() + (every - age));
                return;
            }
        }
        let token = if active {
            // La de Claude: se lee. Si ha caducado, la renueva Claude; solo si no hay ningún
            // Claude en marcha (nadie la tiene en memoria) la renueva nido, en sus cerrojos.
            match live_oauth.filter(|o| !expiring(o, 60_000)) {
                Some(o) => o["accessToken"].as_str().map(str::to_owned),
                None => match self.refresh_live_if_idle(&mut inner, number).await {
                    Some(t) => Some(t),
                    None => {
                        inner
                            .timing
                            .next
                            .insert(number, Instant::now() + Duration::from_secs(60));
                        return;
                    }
                },
            }
        } else {
            if acc.relogin {
                inner
                    .timing
                    .next
                    .insert(number, Instant::now() + OTHERS_EVERY);
                return;
            }
            match self.fresh_token(&mut inner, number, false).await {
                Ok(t) => Some(t),
                Err(e) => {
                    inner.timing.failing.insert(number, e);
                    inner
                        .timing
                        .next
                        .insert(number, Instant::now() + AFTER_ERROR);
                    self.save(&inner);
                    return;
                }
            }
        };
        let Some(mut token) = token else { return };
        let mut retried = false;
        loop {
            match oauth::usage(&self.http, &token).await {
                Ok(v) => {
                    let at = now_s();
                    let usage = oauth::parse_usage(&v, at as f64);
                    let pct = usage.as_ref().and_then(|u| spent(u, at as f64));
                    if let Some(a) = inner.file.accounts.iter_mut().find(|a| a.number == number) {
                        if usage.is_some() {
                            a.usage = usage;
                            a.usage_at = Some(at);
                        }
                        a.relogin = false;
                    }
                    inner.timing.failing.remove(&number);
                    inner.timing.backoff.remove(&number);
                    if let Some(pct) = pct {
                        add_sample(&mut inner.timing, number, at as f64, pct);
                    }
                    let every = every_for(&inner, number, active, at as f64, Instant::now());
                    inner.timing.next.insert(number, Instant::now() + every);
                    self.save(&inner);
                    return;
                }
                Err(UsageError::RateLimited(after)) => {
                    let prev = inner.timing.backoff.get(&number).copied();
                    let wait = prev
                        .map_or(AFTER_429, |p| (p * 2).min(AFTER_429_MAX))
                        .max(Duration::from_secs(after.unwrap_or(0)));
                    inner.timing.backoff.insert(number, wait);
                    inner.timing.last_429.insert(number, Instant::now());
                    inner.timing.next.insert(number, Instant::now() + wait);
                    if !inner.timing.failing.contains_key(&number) {
                        eprintln!(
                            "nido: Anthropic pide esperar con la cuenta {number} ({} s)",
                            wait.as_secs()
                        );
                    }
                    inner
                        .timing
                        .failing
                        .insert(number, "Anthropic pide esperar".into());
                    return;
                }
                Err(UsageError::Unauthorized) if !active && !retried => {
                    // El token de acceso ya no vale aunque no haya caducado: renovarlo una vez.
                    retried = true;
                    match self.fresh_token(&mut inner, number, true).await {
                        Ok(t) => token = t,
                        Err(e) => {
                            inner.timing.failing.insert(number, e);
                            inner
                                .timing
                                .next
                                .insert(number, Instant::now() + AFTER_ERROR);
                            self.save(&inner);
                            return;
                        }
                    }
                }
                Err(UsageError::Unauthorized) => {
                    // La activa: Claude la renovará. Las demás: ya se renovó y sigue sin valer.
                    if !active {
                        if let Some(a) = inner.file.accounts.iter_mut().find(|a| a.number == number)
                        {
                            a.relogin = true;
                        }
                        self.save(&inner);
                    }
                    inner
                        .timing
                        .next
                        .insert(number, Instant::now() + AFTER_ERROR);
                    return;
                }
                Err(UsageError::Other(e)) => {
                    if inner.timing.failing.get(&number) != Some(&e) {
                        eprintln!("nido: no se pudo medir el uso de la cuenta {number}: {e}");
                    }
                    inner.timing.failing.insert(number, e);
                    inner
                        .timing
                        .next
                        .insert(number, Instant::now() + AFTER_ERROR);
                    return;
                }
            }
        }
    }

    /// Renueva la sesión de Claude si ha caducado y no hay ningún Claude en marcha (en un equipo
    /// sin Claude abierto nadie la renueva, y sin ella no se sabe el uso). Dentro de los cerrojos
    /// de Claude: uno que arranque entretanto espera y lee la nueva.
    async fn refresh_live_if_idle(&self, inner: &mut Inner, number: u32) -> Option<String> {
        let live = self.live.clone();
        let (locks, oauth) = blocking(move || -> Option<_> {
            if crate::claude::any_running() {
                return None;
            }
            let locks = live.credentials_lock().ok()?;
            let oauth = live.read_oauth().ok()??;
            Some((locks, oauth))
        })
        .await?;
        if !expiring(&oauth, 60_000) {
            return oauth["accessToken"].as_str().map(str::to_owned);
        }
        let refresh = oauth["refreshToken"].as_str()?.to_owned();
        let tokens = match oauth::refresh(&self.http, &refresh).await {
            Ok(t) => t,
            Err(RefreshError::Dead) => {
                eprintln!(
                    "nido: la sesión de Claude de este equipo ha caducado: hay que volver a entrar"
                );
                set_relogin(inner, number, true);
                self.save(inner);
                return None;
            }
            Err(RefreshError::Transient(e)) => {
                eprintln!("nido: no se pudo renovar la sesión de Claude: {e}");
                return None;
            }
        };
        let mut fresh = oauth;
        tokens.apply(&mut fresh);
        let live = self.live.clone();
        let written = blocking(move || {
            let r = live.swap_oauth_locked(&fresh);
            drop(locks);
            r
        })
        .await;
        match written {
            Ok(_) => Some(tokens.access_token),
            Err(e) => {
                eprintln!("nido: no se pudo guardar la sesión renovada de Claude: {e}");
                None
            }
        }
    }

    /// El token de acceso de una cuenta guardada (no la activa), renovándolo si va a caducar (o
    /// si `force`). Lo renovado se guarda antes de usarlo: el token de renovación viejo deja de
    /// valer.
    async fn fresh_token(
        &self,
        inner: &mut Inner,
        number: u32,
        force: bool,
    ) -> Result<String, String> {
        let Some(mut creds) = self.load_creds(number) else {
            set_relogin(inner, number, true);
            return Err("no hay sesión guardada de esta cuenta".into());
        };
        if !force && !expiring(&creds, EXPIRY_MARGIN_MS) {
            return creds["accessToken"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "la sesión guardada está incompleta".into());
        }
        let Some(refresh) = creds["refreshToken"].as_str().map(str::to_owned) else {
            set_relogin(inner, number, true);
            return Err("la sesión guardada no se puede renovar".into());
        };
        match oauth::refresh(&self.http, &refresh).await {
            Ok(t) => {
                t.apply(&mut creds);
                self.save_creds(number, &creds)
                    .map_err(|e| format!("no se pudo guardar la sesión renovada: {e}"))?;
                set_relogin(inner, number, false);
                Ok(t.access_token)
            }
            Err(RefreshError::Dead) => {
                set_relogin(inner, number, true);
                Err("la sesión ha caducado: hay que volver a entrar".into())
            }
            Err(RefreshError::Transient(e)) => Err(format!("no se pudo renovar la sesión: {e}")),
        }
    }

    /// Rehace la vista para la web.
    async fn redraw(&self, active: Option<u32>) {
        let inner = self.inner.lock().await;
        let now = now_s();
        let mut accounts: Vec<Account> = inner
            .file
            .accounts
            .iter()
            .map(|a| {
                let is_active = Some(a.number) == active;
                let age = a.usage_at.map(|t| now.saturating_sub(t));
                let fresh = age.is_some_and(|s| s <= FRESH_S);
                let status = if a.relogin {
                    "relogin_required"
                } else if a.usage.is_some() && !fresh {
                    "unavailable"
                } else {
                    "ok"
                };
                Account {
                    number: a.number,
                    email: Some(a.email.clone()),
                    alias: a.alias.clone(),
                    organization: a.organization.clone(),
                    active: is_active,
                    disabled: false,
                    status: Some(status.into()),
                    usage: if fresh { a.usage.clone() } else { None },
                    age_s: if fresh { age.map(|s| s as f64) } else { None },
                    last_good: if fresh { None } else { a.usage.clone() },
                    last_good_age_s: if fresh { None } else { age.map(|s| s as f64) },
                    problem: inner.timing.failing.get(&a.number).cloned(),
                }
            })
            .collect();
        accounts.sort_by_key(|a| a.number);
        let age_s = inner
            .file
            .accounts
            .iter()
            .find(|a| Some(a.number) == active)
            .and_then(|a| a.usage_at)
            .map(|t| now.saturating_sub(t));
        *self.view.lock().expect("vista") = View {
            accounts,
            age_s,
            error: None,
            installed: true,
            auto_switch: inner.file.auto_switch,
            auto_pct: AUTO_PCT,
            last_auto: inner.timing.last_auto.clone(),
        };
    }

    /// Por número, alias o correo. Un correo con varias cuentas (una por organización) no
    /// vale: hay que decir el número.
    fn find<'a>(file: &'a SavedFile, target: &str) -> Result<&'a Saved, String> {
        let t = target.trim();
        if let Ok(n) = t.parse::<u32>() {
            return file
                .accounts
                .iter()
                .find(|a| a.number == n)
                .ok_or_else(|| "no hay ninguna cuenta así".into());
        }
        if let Some(a) = file.accounts.iter().find(|a| a.alias.as_deref() == Some(t)) {
            return Ok(a);
        }
        let same: Vec<&Saved> = file
            .accounts
            .iter()
            .filter(|a| a.email.eq_ignore_ascii_case(t))
            .collect();
        match same.as_slice() {
            [] => Err("no hay ninguna cuenta así".into()),
            [a] => Ok(a),
            many => Err(format!(
                "hay {} cuentas con ese correo (una por organización): usa su número ({})",
                many.len(),
                many.iter()
                    .map(|a| a.number.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// Pasa Claude (`~/.claude`, el de todas las sesiones) a otra cuenta.
    pub async fn switch(&self, target: &str) -> Result<Switched, String> {
        if disabled() {
            return Err(OFF.into());
        }
        if !valid_target(target) {
            return Err("cuenta no válida".into());
        }
        let (identity, _) = self.live_now().await;
        let mut inner = self.inner.lock().await;
        let to = Self::find(&inner.file, target)?.clone();
        let from = number_of(&inner.file.accounts, identity.as_ref())
            .and_then(|n| inner.file.accounts.iter().find(|a| a.number == n))
            .cloned();
        if from.as_ref().is_some_and(|f| f.number == to.number) {
            return Ok(Switched {
                switched: false,
                from: Some(to.reference()),
                to: Some(to.reference()),
                message: Some(format!("La cuenta {} ya es la activa.", to.number)),
                warnings: vec![],
            });
        }
        if to.relogin {
            return Err(format!(
                "la sesión guardada de la cuenta {} ya no vale: vuelve a entrar en ella",
                to.number
            ));
        }
        // Antes de tocar nada de Claude: que la sesión de destino valga (renovarla si toca).
        self.fresh_token(&mut inner, to.number, false)
            .await
            .inspect_err(|_| self.save(&inner))?;
        let creds = self
            .load_creds(to.number)
            .ok_or("no hay sesión guardada de esa cuenta")?;
        let live = self.live.clone();
        let identity_to = to.identity.clone();
        let old = blocking(move || -> std::io::Result<Option<Value>> {
            let old = live.swap_oauth(&creds)?;
            live.write_identity(&identity_to)?;
            Ok(old)
        })
        .await
        .map_err(|e| format!("no se pudo cambiar la cuenta de Claude: {e}"))?;
        let mut warnings = Vec::new();
        // La sesión que tenía Claude es la más reciente de la cuenta que deja: se guarda.
        match (&from, old) {
            (Some(f), Some(old)) => {
                // Sale de Claude: vale seguro.
                set_relogin(&mut inner, f.number, false);
                if let Err(e) = self.save_creds(f.number, &old) {
                    warnings.push(format!(
                        "no se pudo guardar la sesión de la cuenta {}: {e}",
                        f.number
                    ));
                }
            }
            (None, Some(old)) if identity.is_some() => {
                // Una cuenta que no estaba apuntada (entró con `claude /login`): se apunta.
                let n = adopt(&mut inner.file, identity.as_ref().expect("identidad"));
                if let Some((n, _)) = n {
                    let _ = self.save_creds(n, &old);
                }
            }
            _ => {}
        }
        if let Some(a) = inner
            .file
            .accounts
            .iter_mut()
            .find(|a| a.number == to.number)
        {
            a.relogin = false;
        }
        // Las dos cuentas cambian de ritmo: medirlas ya, y su ritmo de antes ya no vale.
        inner.timing.next.remove(&to.number);
        inner.timing.samples.remove(&to.number);
        if let Some(f) = &from {
            inner.timing.next.remove(&f.number);
            inner.timing.samples.remove(&f.number);
        }
        inner.timing.switched_at = Some(Instant::now());
        inner.timing.switched_ms = Some(oauth::now_ms());
        self.save(&inner);
        drop(inner);
        // La vista ya con la nueva activa (la web la pide en cuanto contesta esto).
        self.redraw(Some(to.number)).await;
        self.kick.notify_one();
        Ok(Switched {
            switched: true,
            from: from.map(|f| f.reference()),
            to: Some(to.reference()),
            message: None,
            warnings,
        })
    }

    /// Empieza a entrar en una cuenta: el enlace que hay que abrir.
    pub fn login_start(&self, hint: Option<&str>) -> (String, String) {
        let s = oauth::start(hint);
        let mut logins = self.logins.lock().expect("entradas");
        logins.retain(|_, p| p.at.elapsed() < LOGIN_TTL);
        if logins.len() >= 8
            && let Some(k) = logins
                .iter()
                .min_by_key(|(_, p)| p.at)
                .map(|(k, _)| k.clone())
        {
            logins.remove(&k);
        }
        logins.insert(
            s.state.clone(),
            Pending {
                verifier: s.verifier,
                at: Instant::now(),
            },
        );
        (s.url, s.state)
    }

    /// Acaba de entrar con el código que enseñó la página. Si la cuenta ya estaba, se le pone la
    /// sesión nueva (y, si es la activa, también a Claude).
    pub async fn login_finish(
        &self,
        state: Option<&str>,
        pasted: &str,
    ) -> Result<LoggedIn, String> {
        if disabled() {
            return Err(OFF.into());
        }
        let (code, pasted_state) = oauth::parse_pasted(pasted)?;
        let state = match (pasted_state, state) {
            (Some(p), Some(s)) if p != s => {
                return Err(
                    "ese código es de otro inicio de sesión: abre el enlace de este".into(),
                );
            }
            (Some(p), _) => p,
            (None, Some(s)) => s.to_owned(),
            (None, None) => {
                return Err(
                    "falta el final del código (lo que va tras «#»): cópialo entero".into(),
                );
            }
        };
        let pending = self
            .logins
            .lock()
            .expect("entradas")
            .remove(&state)
            .filter(|p| p.at.elapsed() < LOGIN_TTL)
            .ok_or("ese inicio de sesión ya no vale (caducó o ya se usó): vuelve a empezar")?;
        let tokens = oauth::exchange(&self.http, &code, &state, &pending.verifier).await?;
        let profile = oauth::profile(&self.http, &tokens.access_token).await?;
        let identity =
            oauth::identity(&profile, &tokens).ok_or("Claude no dice de quién es la cuenta")?;
        let creds = oauth::credential(&tokens, &profile);
        let uuid = identity["accountUuid"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let org = identity["organizationUuid"].as_str().map(str::to_owned);
        let email = identity["emailAddress"]
            .as_str()
            .unwrap_or_default()
            .to_owned();

        let (live_identity, live_oauth) = self.live_now().await;
        let mut inner = self.inner.lock().await;
        let live_number = number_of(&inner.file.accounts, live_identity.as_ref());
        let existing = position_of(&inner.file.accounts, &uuid, org.as_deref());
        let number = match existing {
            Some(i) => inner.file.accounts[i].number,
            None => {
                inner
                    .file
                    .accounts
                    .iter()
                    .map(|a| a.number)
                    .max()
                    .unwrap_or(0)
                    + 1
            }
        };
        let entry = Saved {
            number,
            email: email.clone(),
            uuid: uuid.clone(),
            org_uuid: org.clone(),
            organization: identity["organizationName"].as_str().map(str::to_owned),
            alias: existing.and_then(|i| inner.file.accounts[i].alias.clone()),
            identity: identity.clone(),
            relogin: false,
            usage: existing.and_then(|i| inner.file.accounts[i].usage.clone()),
            usage_at: existing.and_then(|i| inner.file.accounts[i].usage_at),
        };
        match existing {
            Some(i) => inner.file.accounts[i] = entry,
            None => inner.file.accounts.push(entry),
        }
        // Activa si es la que usa Claude o si Claude no tiene ninguna. Una cuenta nueva no puede
        // ser la de Claude salvo que Claude no tenga ninguna apuntada (la misma persona en otra
        // organización es otra cuenta).
        let active = (live_number.is_some() && live_number == Some(number))
            || live_oauth.is_none()
            || (live_number.is_none()
                && live_identity.as_ref().is_some_and(|v| {
                    v["accountUuid"].as_str() == Some(uuid.as_str())
                        && v["organizationUuid"].as_str() == org.as_deref()
                }));
        let result = if active {
            let live = self.live.clone();
            let (c, id) = (creds.clone(), identity.clone());
            blocking(move || -> std::io::Result<()> {
                live.swap_oauth(&c)?;
                live.write_identity(&id)
            })
            .await
            .map_err(|e| format!("no se pudo poner la sesión a Claude: {e}"))
        } else {
            Ok(())
        };
        // Guardada también: si luego se cambia de cuenta, la de Claude la sustituye.
        let saved = self
            .save_creds(number, &creds)
            .map_err(|e| format!("no se pudo guardar la sesión: {e}"));
        inner.timing.next.remove(&number);
        self.save(&inner);
        drop(inner);
        result?;
        saved?;
        // La cuenta ya en la lista (su uso llega en cuanto se mida, en la pasada que se despierta).
        let now_active = if active { Some(number) } else { live_number };
        self.redraw(now_active).await;
        self.kick.notify_one();
        Ok(LoggedIn {
            number,
            email,
            new: existing.is_none(),
            active,
        })
    }

    /// Olvida una cuenta guardada (no la activa).
    pub async fn remove(&self, number: u32) -> Result<(), String> {
        if disabled() {
            return Err(OFF.into());
        }
        let (identity, _) = self.live_now().await;
        let mut inner = self.inner.lock().await;
        let live_number = number_of(&inner.file.accounts, identity.as_ref());
        let i = inner
            .file
            .accounts
            .iter()
            .position(|a| a.number == number)
            .ok_or("no hay ninguna cuenta así")?;
        if Some(number) == live_number {
            return Err("es la que usa Claude ahora: cambia antes a otra".into());
        }
        inner.file.accounts.remove(i);
        inner.file.prime_off.remove(&number);
        let t = &mut inner.timing;
        t.prime_next.remove(&number);
        t.prime_check.remove(&number);
        t.primed.remove(&number);
        t.prime_failing.remove(&number);
        t.prime_fails.remove(&number);
        let _ = std::fs::remove_file(self.creds_path(number));
        self.save(&inner);
        drop(inner);
        self.redraw(live_number).await;
        Ok(())
    }

    /// Las cuentas de cswap (claude-swap): sus números, identidades y sesiones guardadas. La
    /// activa no: su sesión buena es la de Claude.
    fn import_cswap(&self, inner: &mut Inner, home: &Path, live: Option<&Value>) -> usize {
        let Some(root) = cswap_root(home) else {
            return 0;
        };
        let Ok(raw) = std::fs::read(root.join("sequence.json")) else {
            return 0;
        };
        let Ok(seq) = serde_json::from_slice::<Value>(&raw) else {
            return 0;
        };
        let mut n = 0;
        for (num, info) in seq["accounts"].as_object().into_iter().flatten() {
            let (Ok(number), Some(email), Some(uuid)) = (
                num.parse::<u32>(),
                info["email"].as_str(),
                info["uuid"].as_str(),
            ) else {
                continue;
            };
            let org = info["organizationUuid"].as_str();
            if inner
                .file
                .accounts
                .iter()
                .any(|a| a.number == number || a.is(uuid, org))
            {
                continue;
            }
            let identity = std::fs::read(
                root.join("configs")
                    .join(format!(".claude-config-{number}-{email}.json")),
            )
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|mut v| v.get_mut("oauthAccount").map(Value::take))
            .filter(|v| v["accountUuid"].as_str() == Some(uuid))
            .unwrap_or_else(|| {
                serde_json::json!({
                    "accountUuid": uuid,
                    "emailAddress": email,
                    "organizationUuid": org,
                    "organizationName": info["organizationName"],
                })
            });
            let mut relogin = false;
            // La de Claude (el mismo usuario en la misma organización) trae su sesión de Claude.
            let is_live = live.is_some_and(|v| {
                v["accountUuid"].as_str() == Some(uuid)
                    && (v["organizationUuid"].as_str().is_none()
                        || org.is_none()
                        || v["organizationUuid"].as_str() == org)
            });
            if !is_live {
                match cswap_creds(&root, number, email) {
                    Some(c) => {
                        if let Err(e) = self.save_creds(number, &c) {
                            eprintln!(
                                "nido: no se pudo guardar la sesión de la cuenta {number}: {e}"
                            );
                            relogin = true;
                        }
                    }
                    None => relogin = true,
                }
            }
            inner.file.accounts.push(Saved {
                number,
                email: email.to_owned(),
                uuid: uuid.to_owned(),
                org_uuid: org.map(str::to_owned),
                organization: info["organizationName"].as_str().map(str::to_owned),
                alias: info["alias"].as_str().map(str::to_owned),
                identity,
                relogin,
                usage: None,
                usage_at: None,
            });
            n += 1;
        }
        n
    }
}

/// `NIDO_ACCOUNTS=off`: nido no toca las cuentas de Claude (ni las mide, ni las trae de cswap,
/// ni renueva sus sesiones). Para un nido de pruebas o de demostración junto al de verdad.
pub fn disabled() -> bool {
    std::env::var("NIDO_ACCOUNTS").is_ok_and(|v| v.eq_ignore_ascii_case("off"))
}

const OFF: &str = "las cuentas de Claude están desactivadas en este nido (NIDO_ACCOUNTS=off)";

/// Lo que lleva gastado una ventana, si no se ha reiniciado ya desde que se midió.
fn live_pct(w: &oauth::Window, now: f64) -> Option<f64> {
    let gone = w
        .resets_at
        .as_deref()
        .and_then(oauth::ts)
        .is_some_and(|r| r <= now);
    if gone { None } else { w.pct }
}

/// Lo más gastado de una cuenta: su ventana de 5 h, la semanal o la semanal de un modelo (al
/// llegar al límite de un modelo, las sesiones con ese modelo se paran igual). Sin contar las
/// ventanas que ya se han reiniciado desde que se midió.
fn spent(u: &Usage, now: f64) -> Option<f64> {
    [&u.five_hour, &u.seven_day]
        .into_iter()
        .flatten()
        .chain(&u.models)
        .filter_map(|w| live_pct(w, now))
        .reduce(f64::max)
}

/// La cuenta activa y su cupo, como lo ve `wait_quota`.
#[derive(Debug, Clone, PartialEq)]
pub struct Quota {
    pub number: u32,
    /// Su alias, si tiene (el correo no: no sale de nido).
    pub alias: Option<String>,
    /// Tiene cupo con el criterio del cambio automático (lo más gastado por debajo del
    /// [`AUTO_PCT`]); `None` si no se sabe (sin medida reciente, o hay que volver a entrar).
    pub room: Option<bool>,
    /// Cuándo se midió (segundos desde 1970).
    pub measured_at: Option<u64>,
    /// Con una medida reciente: lo más gastado según esa medida (de la ventana de 5 h, de la
    /// semanal o de la semanal de un modelo, aunque se haya reiniciado después) y cuándo se
    /// reinicia esa ventana (segundos desde 1970).
    pub used: Option<f64>,
    pub resets_at: Option<f64>,
}

/// El cupo de la cuenta `active`: sin él si una sesión la vio agotada (hasta su reinicio) o si
/// su medida reciente llega al [`AUTO_PCT`]; con él si la medida reciente queda por debajo (las
/// ventanas reiniciadas desde entonces no cuentan); sin saberlo con una medida vieja o ninguna.
fn quota_of(
    accounts: &[Saved],
    active: Option<u32>,
    exhausted: &HashMap<u32, f64>,
    now: f64,
) -> Option<Quota> {
    let a = accounts.iter().find(|a| Some(a.number) == active)?;
    let fresh = a.usage_at.is_some_and(|t| now - t as f64 <= FRESH_S as f64);
    let room = if exhausted.get(&a.number).is_some_and(|until| *until > now) {
        Some(false)
    } else {
        a.usage
            .as_ref()
            .filter(|_| fresh && !a.relogin)
            .map(|u| spent(u, now).is_none_or(|p| p < AUTO_PCT))
    };
    let top = a.usage.as_ref().filter(|_| fresh).and_then(|u| {
        [&u.five_hour, &u.seven_day]
            .into_iter()
            .flatten()
            .chain(&u.models)
            .filter_map(|w| Some((w.pct?, w)))
            .reduce(|x, y| if y.0 > x.0 { y } else { x })
    });
    Some(Quota {
        number: a.number,
        alias: a.alias.clone(),
        room,
        measured_at: a.usage_at,
        used: top.map(|(p, _)| p),
        resets_at: top.and_then(|(_, w)| w.resets_at.as_deref().and_then(oauth::ts)),
    })
}

/// Apunta una medida de una cuenta (cuándo y lo más gastado); se quedan las dos últimas.
fn add_sample(t: &mut Timing, number: u32, at: f64, pct: f64) {
    let s = t.samples.entry(number).or_default();
    s.push((at, pct));
    if s.len() > 2 {
        s.remove(0);
    }
}

/// El ritmo de gasto (puntos por segundo) entre las dos últimas medidas. Sin ritmo si no hay
/// dos, si no ha pasado el tiempo o si el uso ha bajado (se reinició una ventana entre medias).
fn rate_of(samples: Option<&Vec<(f64, f64)>>) -> Option<f64> {
    let [(t0, p0), (t1, p1)] = samples?.as_slice() else {
        return None;
    };
    (t1 > t0 && p1 >= p0).then(|| (p1 - p0) / (t1 - t0))
}

/// Cuándo medir otra vez la cuenta activa, que va al `pct` y gasta a `rate` puntos por segundo.
/// Lejos del límite, cada [`ACTIVE_EVERY`]. Desde el [`NEAR_PCT`], la mitad de lo que le falta
/// para el [`AUTO_PCT`] a ese ritmo (entre [`MEASURE_MIN`] y [`ACTIVE_EVERY`]). Sin gasto entre
/// las dos últimas medidas, también cada [`ACTIVE_EVERY`] (si se para por el límite, lo dice la
/// sesión: ver [`Accounts::limit_seen`]). Sin ritmo (una sola medida, o una ventana reiniciada),
/// cada [`NEAR_EVERY`] y, desde el [`NEAR_LATE_PCT`], cada [`NEAR_LATE_EVERY`].
fn next_check(pct: Option<f64>, rate: Option<f64>) -> Duration {
    let Some(pct) = pct.filter(|p| *p >= NEAR_PCT) else {
        return ACTIVE_EVERY;
    };
    match rate {
        Some(r) if r <= 0.0 => ACTIVE_EVERY,
        Some(r) => {
            let half = (AUTO_PCT - pct).max(0.0) / r / 2.0;
            Duration::from_secs_f64(
                half.clamp(MEASURE_MIN.as_secs_f64(), ACTIVE_EVERY.as_secs_f64()),
            )
        }
        None if pct < NEAR_LATE_PCT => NEAR_EVERY,
        None => NEAR_LATE_EVERY,
    }
}

/// Cuándo medir otra vez una cuenta (`now` y `at`: ahora, en segundos y como `Instant`):
/// - la activa, según su gasto ([`next_check`]), pero solo si eso sirve de algo: con el cambio
///   automático encendido y alguna cuenta a la que pasar; si no, cada [`ACTIVE_EVERY`];
/// - las demás, con [`others_every`];
/// - y, durante [`AFTER_429_FOR`] tras un «demasiadas peticiones», no antes de
///   [`AFTER_429_FLOOR`].
fn every_for(inner: &Inner, number: u32, active: bool, now: f64, at: Instant) -> Duration {
    let usage = inner
        .file
        .accounts
        .iter()
        .find(|a| a.number == number)
        .and_then(|a| a.usage.as_ref());
    let every = if !active {
        others_every(
            usage,
            now,
            prime_watch(&inner.file, number, now as u64),
            inner.timing.primed.get(&number).copied(),
        )
    } else if inner.file.auto_switch
        && next_account(
            &inner.file.accounts,
            number,
            &skip_list(&inner.timing, now, at),
            now,
        )
        .is_some()
    {
        next_check(
            usage.and_then(|u| spent(u, now)),
            rate_of(inner.timing.samples.get(&number)),
        )
    } else {
        ACTIVE_EVERY
    };
    let after_429 = inner
        .timing
        .last_429
        .get(&number)
        .is_some_and(|t| at.saturating_duration_since(*t) < AFTER_429_FOR);
    if after_429 {
        every.max(AFTER_429_FLOOR)
    } else {
        every
    }
}

/// Las cuentas a las que el cambio automático no pasa ahora: las que fallaron hace poco y las
/// que se quedaron sin uso.
fn skip_list(t: &Timing, now: f64, at: Instant) -> Vec<u32> {
    t.auto_skip
        .iter()
        .filter(|(_, until)| **until > at)
        .map(|(n, _)| *n)
        .chain(
            t.exhausted
                .iter()
                .filter(|(_, until)| **until > now)
                .map(|(n, _)| *n),
        )
        .collect()
}

/// Se arranca la ventana de 5 h de esta cuenta (y se vigila su reinicio): con el cambio
/// automático encendido, y sin que esté apagado para ella o para todas (`now`, segundos).
fn prime_watch(file: &SavedFile, number: u32, now: u64) -> bool {
    file.auto_switch
        && file.prime_off_all.is_none_or(|until| until <= now)
        && file
            .prime_off
            .get(&number)
            .is_none_or(|until| *until <= now)
}

/// No volver a probar el arranque de esta cuenta hasta pasado `wait`.
fn prime_later(inner: &mut Inner, number: u32, wait: Duration) {
    inner
        .timing
        .prime_next
        .insert(number, Instant::now() + wait);
}

/// Cómo queda el arranque tras uno que no ha contado.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PrimeOff {
    /// Lleva tantos seguidos; se vuelve a probar en otra ventana.
    Counted(u32),
    /// Apagado para esta cuenta.
    Account,
    /// Apagado para todas.
    All,
}

/// Apunta un arranque que no ha contado (o que Anthropic ha rechazado) en `now` (segundos): la
/// cuenta no se vuelve a probar hasta [`PRIME_FAILED_RETRY`] (otra ventana); al
/// [`PRIME_FAILS_MAX`] seguido, se apaga para ella [`PRIME_OFF_S`]; y si ya está apagado para
/// [`PRIME_OFF_ACCOUNTS`] cuentas, para todas.
fn prime_failed(inner: &mut Inner, number: u32, now: u64) -> PrimeOff {
    prime_later(inner, number, PRIME_FAILED_RETRY);
    let fails = inner.timing.prime_fails.entry(number).or_default();
    *fails += 1;
    if *fails < PRIME_FAILS_MAX {
        return PrimeOff::Counted(*fails);
    }
    inner.timing.prime_fails.remove(&number);
    let file = &mut inner.file;
    file.prime_off.retain(|_, until| *until > now);
    file.prime_off.insert(number, now + PRIME_OFF_S);
    if file.prime_off.len() >= PRIME_OFF_ACCOUNTS {
        file.prime_off_all = Some(now + PRIME_OFF_S);
        PrimeOff::All
    } else {
        PrimeOff::Account
    }
}

/// Enciende o apaga el cambio automático, y empieza de cero lo suyo: también vuelve a probar el
/// arranque de la ventana de 5 h.
fn reset_auto(inner: &mut Inner, on: bool) {
    inner.file.auto_switch = on;
    inner.file.prime_off.clear();
    inner.file.prime_off_all = None;
    let t = &mut inner.timing;
    t.auto_skip.clear();
    t.auto_stuck = false;
    t.limit_seen = None;
    t.exhausted.clear();
    t.prime_next.clear();
    t.prime_check.clear();
    t.prime_failing.clear();
    t.prime_fails.clear();
}

/// Cuándo medir otra vez una cuenta que no es la activa: cada [`OTHERS_EVERY`]. Si se arrancan
/// las ventanas de 5 h (`watch`) y la suya se reinicia antes, justo después (un minuto), para
/// ver el reinicio enseguida y arrancarla.
fn others_every(usage: Option<&Usage>, now: f64, watch: bool, primed: Option<f64>) -> Duration {
    match usage
        .and_then(|u| five_hour_reset(u, now))
        .or(primed.filter(|r| *r > now))
        .filter(|_| watch)
    {
        Some(r) => Duration::from_secs_f64(
            (r + 60.0 - now).clamp(MEASURE_MIN.as_secs_f64(), OTHERS_EVERY.as_secs_f64()),
        ),
        None => OTHERS_EVERY,
    }
}

/// La línea del registro de un arranque de la ventana de 5 h: el modelo y las cabeceras de
/// límite de la respuesta (solo esas: ver [`oauth::LIMIT_HEADERS`]).
fn prime_said(number: u32, p: &oauth::Primed) -> String {
    let limits = if p.limits.is_empty() {
        "sin cabeceras de límite".to_owned()
    } else {
        p.limits
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "nido: arranque de la ventana de 5 h de la cuenta {number} ({}): {limits}",
        p.model
    )
}

/// Cuándo se reinicia la ventana de 5 h, si está en marcha.
fn five_hour_reset(u: &Usage, now: f64) -> Option<f64> {
    u.five_hour
        .as_ref()?
        .resets_at
        .as_deref()
        .and_then(oauth::ts)
        .filter(|r| *r > now)
}

/// Hace falta arrancar la ventana de 5 h de una cuenta: tiene sesión válida, una medida
/// reciente, la semanal por debajo del [`AUTO_PCT`] y la ventana de 5 h parada (ya reiniciada, o
/// sin fecha de reinicio y sin gastar nada). Una cuenta cuya medida no trae ventana de 5 h no la
/// tiene (Anthropic tampoco manda sus cabeceras al arrancarla): no se arranca.
fn needs_prime(a: &Saved, now: f64) -> bool {
    let fresh = a.usage_at.is_some_and(|t| now - t as f64 <= FRESH_S as f64);
    let Some(u) = a.usage.as_ref().filter(|_| fresh && !a.relogin) else {
        return false;
    };
    let week = u.seven_day.as_ref().and_then(|w| live_pct(w, now));
    if week.is_some_and(|p| p >= AUTO_PCT) {
        return false;
    }
    match &u.five_hour {
        None => false,
        Some(w) => match w.resets_at.as_deref().and_then(oauth::ts) {
            Some(r) => r <= now,
            None => w.pct.unwrap_or(0.0) <= 0.0,
        },
    }
}

/// Hasta cuándo no se vuelve a elegir una cuenta que se quedó sin uso: su próximo reinicio
/// (de cualquiera de sus ventanas), como mucho [`EXHAUSTED_MAX_S`].
fn exhausted_until(u: &Usage, now: f64) -> f64 {
    [&u.five_hour, &u.seven_day]
        .into_iter()
        .flatten()
        .chain(&u.models)
        .filter_map(|w| w.resets_at.as_deref().and_then(oauth::ts))
        .filter(|r| *r > now)
        .reduce(f64::min)
        .map_or(now + EXHAUSTED_UNKNOWN_S, |r| r.min(now + EXHAUSTED_MAX_S))
}

/// Lo que se apunta tras un cambio automático de `from` a `to` (en `now`, segundos): el aviso
/// de límite ya está atendido; si fue por él, `from` no se vuelve a elegir hasta que se reinicie
/// (su medida guardada puede decir que aún le queda); y el cambio, para enseñarlo.
fn after_switch(t: &mut Timing, accounts: &[Saved], from: u32, to: u32, why: Why, now: u64) {
    t.limit_seen = None;
    if why == Why::Seen {
        let until = accounts
            .iter()
            .find(|a| a.number == from)
            .and_then(|a| a.usage.as_ref())
            .map_or(now as f64 + EXHAUSTED_UNKNOWN_S, |u| {
                exhausted_until(u, now as f64)
            });
        t.exhausted.insert(from, until);
    }
    t.last_auto = Some(AutoSwitch {
        at: now,
        from,
        to,
        reason: why.name(),
    });
}

/// Lo que mira el cambio automático (ver [`auto_decision`]).
struct AutoInput<'a> {
    accounts: &'a [Saved],
    active: u32,
    /// Cuentas a las que no pasar ahora (no se pudo hace poco, o se quedaron sin uso).
    skip: &'a [u32],
    /// El ritmo de gasto de la activa (puntos por segundo).
    rate: Option<f64>,
    /// Cuánto falta para la próxima medida de la activa.
    next: Duration,
    /// Una sesión se ha quedado parada por el límite con la activa.
    seen: bool,
    /// Se puede cambiar por adelantado a una cuenta que caduca (ver [`EXPIRING_EVERY`]).
    may_expire: bool,
    /// Ahora (segundos desde 1970).
    now: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Why {
    /// La activa ha llegado al [`AUTO_PCT`].
    Limit { pct: f64 },
    /// A su ritmo, pasaría del 100 % antes de la próxima medida (en `secs`).
    Ahead { pct: f64, secs: f64 },
    /// Una sesión se ha quedado parada por el límite.
    Seen,
    /// Otra cuenta reinicia su semana en `resets_at` con un `left` % sin gastar.
    Expiring { resets_at: f64, left: f64 },
    /// Otra cuenta reinicia su ventana de 5 h en `resets_at` con un `left` % sin gastar.
    Expiring5h { resets_at: f64, left: f64 },
}

impl Why {
    fn name(self) -> &'static str {
        match self {
            Why::Limit { .. } => "limit",
            Why::Ahead { .. } => "ahead",
            Why::Seen => "seen",
            Why::Expiring { .. } => "expiring",
            Why::Expiring5h { .. } => "expiring_5h",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Decision {
    Stay,
    Switch {
        to: u32,
        why: Why,
    },
    /// Habría que cambiar, pero no queda ninguna cuenta a la que pasar.
    Stuck(Why),
}

/// El cambio automático: pasa de la activa a otra ([`next_account`]) si una sesión se ha
/// quedado parada por el límite, si (con un dato reciente) ha llegado al [`AUTO_PCT`] o si, a su
/// ritmo, pasaría del 100 % antes de la próxima medida. Si no, y si `may_expire`, pasa por
/// adelantado a otra que perdería lo que no gaste (la que antes reinicia, y si empatan, la de
/// menor número):
/// - primero, a una cuya ventana de 5 h se reinicia pronto ([`five_hour_expiring`]) y antes
///   que la de la activa (o la activa no tiene ese dato);
/// - si no, a una que reinicia su semana en menos de [`EXPIRING_S`], antes que la activa, con al
///   menos un [`LEFT_MIN`] sin gastar y uso de sobra ahora (por debajo del [`NEAR_PCT`]).
fn auto_decision(i: &AutoInput) -> Decision {
    let Some(cur) = i.accounts.iter().find(|a| a.number == i.active) else {
        return Decision::Stay;
    };
    let fresh = cur
        .usage_at
        .is_some_and(|t| i.now - t as f64 <= FRESH_S as f64);
    let pct = cur
        .usage
        .as_ref()
        .filter(|_| fresh)
        .and_then(|u| spent(u, i.now));
    let why = if i.seen {
        Some(Why::Seen)
    } else {
        pct.and_then(|pct| {
            if pct >= AUTO_PCT {
                return Some(Why::Limit { pct });
            }
            let r = i.rate.filter(|r| *r > 0.0)?;
            // Hasta la próxima medida, pero no más allá de lo normal: tras un 429 puede tardar
            // mucho, y con ese horizonte se cambiaría por nada.
            let horizon = i.next.min(ACTIVE_EVERY).as_secs_f64();
            (pct + r * horizon >= 100.0).then(|| Why::Ahead {
                pct,
                secs: (100.0 - pct) / r,
            })
        })
    };
    if let Some(why) = why {
        return match next_account(i.accounts, cur.number, i.skip, i.now) {
            Some(to) => Decision::Switch { to, why },
            None => Decision::Stuck(why),
        };
    }
    if !i.may_expire {
        return Decision::Stay;
    }
    let cur_5h = cur
        .usage
        .as_ref()
        .filter(|_| fresh)
        .and_then(|u| five_hour_reset(u, i.now));
    let soon = i
        .accounts
        .iter()
        .filter(|c| c.number != cur.number && !c.relogin && !i.skip.contains(&c.number))
        .filter_map(|c| {
            let (r, left) = five_hour_expiring(c, i.now)?;
            cur_5h
                .is_none_or(|cr| cr > r)
                .then_some((c.number, r, left))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    if let Some((to, resets_at, left)) = soon {
        return Decision::Switch {
            to,
            why: Why::Expiring5h { resets_at, left },
        };
    }
    let cur_reset = week_reset(cur, i.now);
    i.accounts
        .iter()
        .filter(|c| c.number != cur.number && !c.relogin && !i.skip.contains(&c.number))
        .filter(|c| {
            c.usage_at
                .is_some_and(|t| i.now - t as f64 <= FRESH_S as f64)
        })
        .filter_map(|c| {
            let u = c.usage.as_ref()?;
            let r = week_reset(c, i.now)?;
            if r - i.now >= EXPIRING_S || cur_reset.is_some_and(|cr| r >= cr) {
                return None;
            }
            let left = 100.0 - live_pct(u.seven_day.as_ref()?, i.now)?;
            // Con uso de sobra ahora: si no, se pasaría a una que hay que dejar enseguida.
            let free = spent(u, i.now).is_none_or(|p| p < NEAR_PCT);
            (left >= LEFT_MIN && free).then_some((c.number, r, left))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)))
        .map_or(Decision::Stay, |(to, resets_at, left)| Decision::Switch {
            to,
            why: Why::Expiring { resets_at, left },
        })
}

/// Una cuenta perdería lo que le queda de su ventana de 5 h: con una medida reciente, se
/// reinicia en menos de [`EXPIRING_5H_S`], le queda al menos un [`LEFT_5H_MIN`] y su semanal (y
/// las de sus modelos) va por debajo del [`AUTO_PCT`]. Cuándo se reinicia y cuánto le queda.
fn five_hour_expiring(a: &Saved, now: f64) -> Option<(f64, f64)> {
    let fresh = a.usage_at.is_some_and(|t| now - t as f64 <= FRESH_S as f64);
    let u = a.usage.as_ref().filter(|_| fresh && !a.relogin)?;
    let r = five_hour_reset(u, now).filter(|r| r - now < EXPIRING_5H_S)?;
    let left = 100.0 - live_pct(u.five_hour.as_ref()?, now)?;
    let week_ok = u
        .seven_day
        .iter()
        .chain(&u.models)
        .filter_map(|w| live_pct(w, now))
        .all(|p| p < AUTO_PCT);
    (left >= LEFT_5H_MIN && week_ok).then_some((r, left))
}

/// Cuándo reinicia su semana una cuenta (si se sabe y no ha pasado ya).
fn week_reset(a: &Saved, now: f64) -> Option<f64> {
    a.usage
        .as_ref()?
        .seven_day
        .as_ref()?
        .resets_at
        .as_deref()
        .and_then(oauth::ts)
        .filter(|r| *r > now)
}

/// «HH:MM», en la hora de este equipo.
fn clock(secs: f64) -> String {
    crate::sys::local_time((secs.max(0.0) * 1000.0) as u64)
        .map_or_else(String::new, |t| format!("{:02}:{:02}", t.hour, t.min))
}

/// A qué cuenta pasa el cambio automático desde `from`: de las que tienen sesión guardada válida,
/// no están en `skip` y no van ya al [`AUTO_PCT`], primero las que perderían lo que les queda de
/// su ventana de 5 h ([`five_hour_expiring`]), la que antes la reinicia; después, la que antes
/// reinicia su semana (lo que no gaste de ella es lo primero que se pierde); sin ese dato, al
/// final. Si empatan, la de menor número.
fn next_account(accounts: &[Saved], from: u32, skip: &[u32], now: f64) -> Option<u32> {
    accounts
        .iter()
        .filter(|a| a.number != from && !a.relogin && !skip.contains(&a.number))
        .filter(|a| {
            a.usage
                .as_ref()
                .and_then(|u| spent(u, now))
                .is_none_or(|p| p < AUTO_PCT)
        })
        .min_by(|a, b| {
            let soon = |x: &Saved| five_hour_expiring(x, now).map(|(r, _)| r);
            let first = match (soon(a), soon(b)) {
                (Some(x), Some(y)) => x.total_cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            };
            let order = first.then(match (week_reset(a, now), week_reset(b, now)) {
                (Some(x), Some(y)) => x.total_cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            });
            order.then(a.number.cmp(&b.number))
        })
        .map(|a| a.number)
}

fn set_relogin(inner: &mut Inner, number: u32, v: bool) {
    if let Some(a) = inner.file.accounts.iter_mut().find(|a| a.number == number) {
        a.relogin = v;
    }
}

/// La credencial caduca dentro de menos de `margin_ms` (o no dice cuándo).
fn expiring(oauth: &Value, margin_ms: u64) -> bool {
    oauth["expiresAt"]
        .as_u64()
        .is_none_or(|t| t <= oauth::now_ms() + margin_ms)
}

/// La cuenta guardada de un usuario en una organización. Un mismo usuario (el mismo correo) puede
/// estar en varias organizaciones, y cada una es una cuenta distinta: primero la de su misma
/// organización; si no hay, una apuntada sin organización, pero solo si no hay dudas.
fn position_of(accounts: &[Saved], uuid: &str, org: Option<&str>) -> Option<usize> {
    if let Some(i) = accounts
        .iter()
        .position(|a| a.uuid == uuid && a.org_uuid.as_deref() == org)
    {
        return Some(i);
    }
    let mut loose = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| a.is(uuid, org))
        .map(|(i, _)| i);
    match (loose.next(), loose.next()) {
        (Some(i), None) => Some(i),
        _ => None,
    }
}

/// El número de la cuenta de una identidad de Claude (`oauthAccount`).
fn number_of(accounts: &[Saved], identity: Option<&Value>) -> Option<u32> {
    let id = identity?;
    let uuid = id["accountUuid"].as_str()?;
    position_of(accounts, uuid, id["organizationUuid"].as_str()).map(|i| accounts[i].number)
}

/// Apunta la cuenta de esta identidad si no estaba (o le pone la identidad al día). Devuelve su
/// número y si algo ha cambiado.
fn adopt(file: &mut SavedFile, identity: &Value) -> Option<(u32, bool)> {
    let uuid = identity["accountUuid"].as_str()?;
    let org = identity["organizationUuid"].as_str();
    if let Some(i) = position_of(&file.accounts, uuid, org) {
        let a = &mut file.accounts[i];
        // Claude completa la identidad con el tiempo: quedarse con la suya.
        let changed = a.identity != *identity;
        if changed {
            a.identity = identity.clone();
            if let Some(e) = identity["emailAddress"].as_str() {
                a.email = e.to_owned();
            }
            if let Some(o) = identity["organizationName"].as_str() {
                a.organization = Some(o.to_owned());
            }
        }
        return Some((a.number, changed));
    }
    if file.accounts.iter().any(|a| a.is(uuid, org)) {
        // Sin organización y con varias del mismo usuario: no se sabe cuál es; mejor no apuntarla.
        return None;
    }
    let number = file.accounts.iter().map(|a| a.number).max().unwrap_or(0) + 1;
    file.accounts.push(Saved {
        number,
        email: identity["emailAddress"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        uuid: uuid.to_owned(),
        org_uuid: org.map(str::to_owned),
        organization: identity["organizationName"].as_str().map(str::to_owned),
        alias: None,
        identity: identity.clone(),
        relogin: false,
        usage: None,
        usage_at: None,
    });
    Some((number, true))
}

fn cswap_root(home: &Path) -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"));
    [xdg.join("claude-swap"), home.join(".claude-swap-backup")]
        .into_iter()
        .find(|d| d.join("sequence.json").is_file())
}

/// La sesión guardada de una cuenta de cswap: un fichero en base64 o, en macOS, el llavero.
fn cswap_creds(root: &Path, number: u32, email: &str) -> Option<Value> {
    use base64::Engine;
    let from_json = |raw: &str| -> Option<Value> {
        let mut v: Value = serde_json::from_str(raw).ok()?;
        v.get_mut("claudeAiOauth")
            .map(Value::take)
            .filter(Value::is_object)
    };
    let enc = root
        .join("credentials")
        .join(format!(".creds-{number}-{email}.enc"));
    if let Ok(b) = std::fs::read_to_string(&enc) {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b.trim())
            .ok()?;
        return from_json(&String::from_utf8(decoded).ok()?);
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-a",
                &format!("account-{number}-{email}"),
                "-s",
                "claude-swap",
                "-w",
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        if out.status.success() {
            return from_json(String::from_utf8_lossy(&out.stdout).trim_end_matches('\n'));
        }
    }
    None
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f)
        .await
        .expect("tarea de fondo")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        assert!(valid_target("3"));
        assert!(valid_target("ana@example.com"));
        assert!(!valid_target("-3"));
        assert!(!valid_target("a b"));
        assert!(!valid_target(""));
    }

    fn acc(number: u32, five: f64, week: f64, resets: &str) -> Saved {
        let w = |pct| crate::oauth::Window {
            name: None,
            pct: Some(pct),
            resets_at: Some(resets.to_owned()),
            expected_pct: None,
            ahead_of_pace: None,
            will_last_to_reset: None,
            projected_exhaustion_at: None,
        };
        Saved {
            number,
            uuid: format!("u{number}"),
            usage: Some(Usage {
                five_hour: Some(w(five)),
                seven_day: Some(w(week)),
                models: vec![],
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_quota_of_the_active_account() {
        let now = 1_800_000_000u64; // 2027-01-15T08:00:00Z
        let later = "2027-01-15T10:00:00Z";
        let gone = "2027-01-15T07:00:00Z";
        let measured = |mut a: Saved, at: u64| {
            a.usage_at = Some(at);
            a.email = format!("c{}@example.com", a.number);
            a
        };
        let mut low = measured(acc(1, 40.0, 50.0, later), now - 60);
        low.alias = Some("trabajo".into());
        let full = measured(acc(2, 99.5, 50.0, later), now - 60);
        let reset = measured(acc(3, 100.0, 60.0, gone), now - 60);
        let stale = measured(acc(4, 10.0, 10.0, later), now - FRESH_S - 1);
        let unmeasured = acc(5, 0.0, 0.0, later);
        let mut relogin = measured(acc(6, 10.0, 10.0, later), now - 60);
        relogin.relogin = true;
        let list = vec![
            low,
            full,
            reset,
            stale,
            Saved {
                usage: None,
                ..unmeasured
            },
            relogin,
        ];
        let none = HashMap::new();
        let q = |n: u32, ex: &HashMap<u32, f64>| quota_of(&list, Some(n), ex, now as f64);
        assert_eq!(
            q(1, &none),
            Some(Quota {
                number: 1,
                alias: Some("trabajo".into()),
                room: Some(true),
                measured_at: Some(now - 60),
                used: Some(50.0),
                resets_at: Some(now as f64 + 7200.0),
            })
        );
        assert_eq!(
            q(2, &none).unwrap().alias,
            None,
            "sin alias; el correo, nunca"
        );
        assert_eq!(q(2, &none).unwrap().used, Some(99.5));
        // Lo medido, aunque la ventana ya se haya reiniciado (lo dirá la medida siguiente).
        let r = q(3, &none).unwrap();
        assert_eq!(
            (r.used, r.resets_at),
            (Some(100.0), Some(now as f64 - 3600.0))
        );
        assert_eq!(q(4, &none).unwrap().used, None, "medida vieja");
        assert_eq!(q(2, &none).unwrap().room, Some(false), "al límite");
        assert_eq!(
            q(3, &none).unwrap().room,
            Some(true),
            "la ventana llena ya se reinició"
        );
        assert_eq!(q(4, &none).unwrap().room, None, "medida vieja: no se sabe");
        assert_eq!(q(5, &none).unwrap().room, None, "sin medir");
        assert_eq!(q(6, &none).unwrap().room, None, "hay que volver a entrar");
        // Agotada según una sesión, hasta su reinicio: sin cupo aunque la medida diga otra cosa.
        let ex = HashMap::from([(1, now as f64 + 600.0)]);
        assert_eq!(q(1, &ex).unwrap().room, Some(false));
        let past = HashMap::from([(1, now as f64 - 1.0)]);
        assert_eq!(q(1, &past).unwrap().room, Some(true));
        assert_eq!(quota_of(&list, None, &none, now as f64), None);
        assert_eq!(quota_of(&list, Some(9), &none, now as f64), None);
    }

    #[test]
    fn spent_ignores_windows_already_reset() {
        let now = 1_800_000_000.0; // 2027-01-15
        let later = "2027-01-16T00:00:00Z";
        let gone = "2027-01-01T00:00:00Z";
        assert_eq!(
            spent(acc(1, 40.0, 99.5, later).usage.as_ref().unwrap(), now),
            Some(99.5)
        );
        assert_eq!(
            spent(acc(1, 40.0, 99.5, gone).usage.as_ref().unwrap(), now),
            None
        );
    }

    fn model(name: &str, pct: f64, resets: &str) -> crate::oauth::Window {
        crate::oauth::Window {
            name: Some(name.into()),
            pct: Some(pct),
            resets_at: Some(resets.into()),
            expected_pct: None,
            ahead_of_pace: None,
            will_last_to_reset: None,
            projected_exhaustion_at: None,
        }
    }

    #[test]
    fn spent_counts_the_weekly_limit_of_each_model() {
        let now = 1_800_000_000.0;
        let later = "2027-01-16T00:00:00Z";
        let gone = "2027-01-01T00:00:00Z";
        let mut a = acc(1, 40.0, 50.0, later);
        a.usage.as_mut().unwrap().models = vec![model("Fable", 99.5, later)];
        assert_eq!(spent(a.usage.as_ref().unwrap(), now), Some(99.5));
        // La de un modelo que ya se ha reiniciado no cuenta.
        a.usage.as_mut().unwrap().models = vec![model("Fable", 99.5, gone)];
        assert_eq!(spent(a.usage.as_ref().unwrap(), now), Some(50.0));
    }

    #[test]
    fn the_active_account_is_measured_more_often_near_the_limit() {
        let s = Duration::from_secs;
        // Lejos del límite (o sin dato), como siempre.
        assert_eq!(next_check(None, None), ACTIVE_EVERY);
        assert_eq!(next_check(Some(79.9), Some(1.0)), ACTIVE_EVERY);
        // Sin ritmo: 90 s hasta el 90 %, 45 s desde ahí.
        assert_eq!(next_check(Some(80.0), None), s(90));
        assert_eq!(next_check(Some(89.0), None), s(90));
        assert_eq!(next_check(Some(90.0), None), s(45));
        // Sin gasto entre las dos últimas: como siempre (si se para, lo dice la sesión).
        assert_eq!(next_check(Some(95.0), Some(0.0)), ACTIVE_EVERY);
        // Con ritmo: la mitad de lo que falta para el 99 %, entre 30 s y 180 s.
        assert_eq!(next_check(Some(89.0), Some(0.05)), s(100)); // 10 puntos en 200 s
        assert_eq!(next_check(Some(80.0), Some(0.01)), s(180)); // 1900 s: el tope
        assert_eq!(next_check(Some(97.0), Some(0.1)), s(30)); // 10 s: el mínimo
        assert_eq!(next_check(Some(99.5), Some(0.1)), s(30));
    }

    #[test]
    fn the_active_account_is_measured_often_only_if_it_helps() {
        let now = 1_800_000_000.0;
        let at = Instant::now();
        let mut inner = Inner {
            file: SavedFile {
                accounts: fresh_accounts(95.0, now),
                ..Default::default()
            },
            timing: Timing::default(),
        };
        // Sin cambio automático, como siempre.
        assert_eq!(every_for(&inner, 1, true, now, at), ACTIVE_EVERY);
        inner.file.auto_switch = true;
        assert_eq!(every_for(&inner, 1, true, now, at), NEAR_LATE_EVERY);
        // Sin otra cuenta a la que pasar, tampoco sirve de nada.
        inner
            .timing
            .auto_skip
            .insert(2, at + Duration::from_secs(60));
        inner.timing.exhausted.insert(3, now + 60.0);
        assert_eq!(every_for(&inner, 1, true, now, at), ACTIVE_EVERY);
        inner.timing.auto_skip.clear();
        // Tras un 429, no menos de 90 s durante una hora, aunque la medida salga bien.
        inner.timing.last_429.insert(1, at);
        assert_eq!(every_for(&inner, 1, true, now, at), AFTER_429_FLOOR);
        let later = at + AFTER_429_FOR;
        assert_eq!(every_for(&inner, 1, true, now, later), NEAR_LATE_EVERY);
        // A las demás no les cambia nada (se miden cada 10 min).
        assert_eq!(every_for(&inner, 2, false, now, at), OTHERS_EVERY);
    }

    #[test]
    fn spending_rate_from_the_last_two_measures() {
        let mut t = Timing::default();
        assert_eq!(rate_of(t.samples.get(&1)), None);
        add_sample(&mut t, 1, 1000.0, 80.0);
        assert_eq!(
            rate_of(t.samples.get(&1)),
            None,
            "con una sola no hay ritmo"
        );
        add_sample(&mut t, 1, 1100.0, 85.0);
        assert_eq!(rate_of(t.samples.get(&1)), Some(0.05));
        // Se quedan las dos últimas.
        add_sample(&mut t, 1, 1200.0, 95.0);
        assert_eq!(rate_of(t.samples.get(&1)), Some(0.1));
        // Ha bajado: se reinició una ventana, no se sabe el ritmo.
        add_sample(&mut t, 1, 1300.0, 3.0);
        assert_eq!(rate_of(t.samples.get(&1)), None);
    }

    /// Cuentas con dato reciente en `now` (la 1, la activa, al `pct`; las demás con todo libre).
    fn fresh_accounts(pct: f64, now: f64) -> Vec<Saved> {
        let r = "2027-01-16T00:00:00Z";
        let mut list = vec![
            acc(1, pct, 10.0, r),
            acc(2, 5.0, 10.0, r),
            acc(3, 5.0, 10.0, r),
        ];
        for a in &mut list {
            a.usage_at = Some(now as u64 - 10);
        }
        list
    }

    fn input<'a>(accounts: &'a [Saved], now: f64) -> AutoInput<'a> {
        AutoInput {
            accounts,
            active: 1,
            skip: &[],
            rate: None,
            next: Duration::from_secs(45),
            seen: false,
            may_expire: false,
            now,
        }
    }

    #[test]
    fn auto_switches_at_the_limit_or_before_it() {
        let now = 1_800_000_000.0;
        let list = fresh_accounts(95.0, now);
        assert_eq!(auto_decision(&input(&list, now)), Decision::Stay);
        // Al 99 %: cambia.
        let list = fresh_accounts(99.0, now);
        assert_eq!(
            auto_decision(&input(&list, now)),
            Decision::Switch {
                to: 2,
                why: Why::Limit { pct: 99.0 }
            }
        );
        // Al 97 % y a 0,1 puntos por segundo, en 45 s pasaría del 100 %: cambia ya.
        let list = fresh_accounts(97.0, now);
        let ahead = AutoInput {
            rate: Some(0.1),
            ..input(&list, now)
        };
        assert!(matches!(
            auto_decision(&ahead),
            Decision::Switch {
                to: 2,
                why: Why::Ahead { secs, .. }
            } if (secs - 30.0).abs() < 1e-9
        ));
        // A ese ritmo, pero midiendo otra vez en 20 s: aún no.
        let soon = AutoInput {
            next: Duration::from_secs(20),
            ..ahead
        };
        assert_eq!(auto_decision(&soon), Decision::Stay);
        // Tras un 429 la próxima medida puede tardar: el horizonte no pasa de 180 s.
        let list = fresh_accounts(97.0, now);
        let late = AutoInput {
            rate: Some(0.01),
            next: Duration::from_secs(600),
            ..input(&list, now)
        };
        assert_eq!(auto_decision(&late), Decision::Stay);
        // Un dato viejo no decide nada.
        let mut list = fresh_accounts(99.5, now);
        list[0].usage_at = Some(now as u64 - FRESH_S - 1);
        assert_eq!(auto_decision(&input(&list, now)), Decision::Stay);
    }

    #[test]
    fn a_session_stopped_by_the_limit_switches_at_once() {
        let now = 1_800_000_000.0;
        // Aunque la medida diga que le queda (o sea vieja).
        let mut list = fresh_accounts(40.0, now);
        list[0].usage_at = None;
        let seen = AutoInput {
            seen: true,
            ..input(&list, now)
        };
        assert_eq!(
            auto_decision(&seen),
            Decision::Switch {
                to: 2,
                why: Why::Seen
            }
        );
        // Sin otra a la que pasar: atascado.
        let only = &list[..1];
        let seen = AutoInput {
            seen: true,
            ..input(only, now)
        };
        assert_eq!(auto_decision(&seen), Decision::Stuck(Why::Seen));
        // Las de `skip` (agotadas o que fallaron) no se eligen.
        let seen = AutoInput {
            seen: true,
            skip: &[2],
            ..input(&list, now)
        };
        assert_eq!(
            auto_decision(&seen),
            Decision::Switch {
                to: 3,
                why: Why::Seen
            }
        );
    }

    /// Unas cuentas en un directorio de prueba (sin tocar las de verdad).
    fn temp_accounts() -> (tempfile::TempDir, Arc<Accounts>) {
        let dir = tempfile::tempdir().unwrap();
        let acc = Accounts::new(dir.path(), &dir.path().join("data"));
        (dir, acc)
    }

    async fn notified(n: &Notify) -> bool {
        tokio::time::timeout(Duration::from_millis(50), n.notified())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_limit_notice_counts_only_if_recent_and_from_the_current_account() {
        let (_dir, acc) = temp_accounts();
        let now = 1_800_000_000_000u64;
        let seen = || async { acc.inner.lock().await.timing.limit_seen };
        // Sin cambio automático, nada.
        acc.note_limit(now - 1000, now).await;
        assert_eq!(seen().await, None);
        acc.inner.lock().await.file.auto_switch = true;
        // Sin hora, o de hace más de 2 min: no dice nada de ahora.
        acc.note_limit(0, now).await;
        acc.note_limit(now - NOTICE_MAX_AGE_MS - 1, now).await;
        assert_eq!(seen().await, None);
        // Reciente: la activa está agotada, y la pasada se despierta.
        acc.note_limit(now - 1000, now).await;
        assert_eq!(seen().await, Some(now - 1000));
        assert!(notified(&acc.kick).await);
        // Tras un cambio, un aviso de antes es de la cuenta de antes: solo se retoman las
        // sesiones, una vez por cambio.
        {
            let mut inner = acc.inner.lock().await;
            inner.timing.limit_seen = None;
            inner.timing.switched_ms = Some(now - 30_000);
        }
        acc.note_limit(now - 40_000, now).await;
        assert_eq!(seen().await, None);
        assert!(notified(acc.auto_switched()).await);
        // También los de justo después (una petición que ya había salido): sin repetir.
        acc.note_limit(now - 30_000 + SWITCH_SETTLE_MS, now).await;
        assert_eq!(seen().await, None);
        assert!(!notified(acc.auto_switched()).await);
        // Uno posterior es de la cuenta nueva.
        acc.note_limit(now - 10_000, now).await;
        assert_eq!(seen().await, Some(now - 10_000));
        // Otro cambio: se puede retomar otra vez.
        acc.inner.lock().await.timing.switched_ms = Some(now - 5_000);
        acc.note_limit(now - 6_000, now).await;
        assert!(notified(acc.auto_switched()).await);
        // Ya retomadas, un aviso posterior es de la cuenta nueva, aunque caiga en los 10 s.
        {
            let mut inner = acc.inner.lock().await;
            inner.timing.limit_seen = None;
            inner.timing.resumed_ms = Some(now - 3_000);
        }
        acc.note_limit(now - 4_000, now).await;
        assert_eq!(
            seen().await,
            None,
            "anterior a retomar: de la cuenta de antes"
        );
        acc.note_limit(now - 2_000, now).await;
        assert_eq!(seen().await, Some(now - 2_000));
        assert!(notified(&acc.kick).await);
        // Lo retomado tras un cambio anterior no cuenta para el siguiente.
        {
            let mut inner = acc.inner.lock().await;
            inner.timing.limit_seen = None;
            inner.timing.switched_ms = Some(now - 1_000);
        }
        acc.note_limit(now - 500, now).await;
        assert_eq!(seen().await, None);
        assert!(notified(acc.auto_switched()).await);
    }

    #[test]
    fn after_a_switch_by_a_limit_notice_the_old_account_waits() {
        let now = 1_800_000_000u64; // 2027-01-15T08:00:00Z
        let mut a1 = acc(1, 50.0, 50.0, "2027-01-20T00:00:00Z");
        a1.usage
            .as_mut()
            .unwrap()
            .five_hour
            .as_mut()
            .unwrap()
            .resets_at = Some("2027-01-15T10:00:00Z".into());
        let list = vec![a1, acc(2, 0.0, 0.0, "2027-01-20T00:00:00Z")];
        let mut t = Timing {
            limit_seen: Some(1),
            ..Default::default()
        };
        after_switch(&mut t, &list, 1, 2, Why::Seen, now);
        assert_eq!(t.limit_seen, None);
        assert_eq!(t.exhausted.get(&1), Some(&(now as f64 + 7200.0)));
        let last = t.last_auto.clone().unwrap();
        assert_eq!((last.from, last.to, last.reason), (1, 2, "seen"));
        // Por llegar al límite no se marca: su medida ya lo dice.
        let mut t = Timing::default();
        after_switch(&mut t, &list, 1, 2, Why::Limit { pct: 99.0 }, now);
        assert!(t.exhausted.is_empty());
        assert_eq!(t.last_auto.unwrap().reason, "limit");
    }

    /// `auto()` de verdad, con el Claude de un directorio de prueba. No en macOS: allí la
    /// credencial de Claude está en el llavero del usuario, y cambiar de cuenta la escribiría.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn auto_switches_after_a_session_stops_by_the_limit() {
        let (dir, acc) = temp_accounts();
        let home = dir.path();
        let now = now_s();
        let resets = crate::oauth::iso((now + 3 * 86400) as f64);
        let identity = |n: u32| serde_json::json!({"accountUuid": format!("u{n}"), "emailAddress": format!("c{n}@example.com")});
        let far = oauth::now_ms() + 86_400_000;
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(
            home.join(".claude/.credentials.json"),
            serde_json::json!({"claudeAiOauth": {"accessToken": "a1", "refreshToken": "r1", "expiresAt": far}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join(".claude.json"),
            serde_json::json!({"oauthAccount": identity(1)}).to_string(),
        )
        .unwrap();
        acc.save_creds(
            2,
            &serde_json::json!({"accessToken": "a2", "refreshToken": "r2", "expiresAt": far}),
        )
        .unwrap();
        {
            let mut inner = acc.inner.lock().await;
            inner.file.auto_switch = true;
            for n in [1, 2] {
                let mut a = self::acc(n, 30.0, 30.0, &resets);
                a.identity = identity(n);
                a.usage_at = Some(now);
                inner.file.accounts.push(a);
            }
        }
        // La 1 va al 30 %, pero una sesión se ha parado por su límite.
        acc.note_limit(oauth::now_ms() - 1000, oauth::now_ms())
            .await;
        assert!(acc.auto(Some(1)).await);
        assert_eq!(acc.active_number().await, Some(2));
        let claude: Value =
            serde_json::from_slice(&std::fs::read(home.join(".claude/.credentials.json")).unwrap())
                .unwrap();
        assert_eq!(claude["claudeAiOauth"]["accessToken"], "a2");
        assert_eq!(acc.load_creds(1).unwrap()["accessToken"], "a1");
        {
            let inner = acc.inner.lock().await;
            assert_eq!(inner.timing.limit_seen, None);
            assert!(inner.timing.exhausted.contains_key(&1));
            assert_eq!(inner.timing.last_auto.as_ref().unwrap().reason, "seen");
        }
        assert!(notified(acc.auto_switched()).await);
        assert_eq!(acc.view().last_auto.unwrap().to, 2);
        // Ya atendido: la pasada siguiente no cambia otra vez.
        assert!(!acc.auto(Some(2)).await);
    }

    #[test]
    fn an_exhausted_account_waits_for_its_next_reset() {
        let now = 1_800_000_000.0; // 2027-01-15T08:00:00Z
        let mut a = acc(1, 50.0, 50.0, "2027-01-20T00:00:00Z");
        a.usage
            .as_mut()
            .unwrap()
            .five_hour
            .as_mut()
            .unwrap()
            .resets_at = Some("2027-01-15T10:00:00Z".into());
        assert_eq!(
            exhausted_until(a.usage.as_ref().unwrap(), now),
            now + 7200.0
        );
        // Lejos o sin reinicio conocido: un tope.
        let far = acc(1, 50.0, 50.0, "2027-01-20T00:00:00Z");
        assert_eq!(
            exhausted_until(far.usage.as_ref().unwrap(), now),
            now + EXHAUSTED_MAX_S
        );
        let gone = acc(1, 50.0, 50.0, "2027-01-01T00:00:00Z");
        assert_eq!(
            exhausted_until(gone.usage.as_ref().unwrap(), now),
            now + EXHAUSTED_UNKNOWN_S
        );
    }

    #[test]
    fn a_stopped_five_hour_window_needs_starting() {
        let now = 1_800_000_000.0; // 2027-01-15T08:00:00Z
        let week = "2027-01-20T00:00:00Z";
        let with_five = |pct: f64, resets: Option<&str>| {
            let mut a = acc(1, pct, 30.0, week);
            a.usage
                .as_mut()
                .unwrap()
                .five_hour
                .as_mut()
                .unwrap()
                .resets_at = resets.map(str::to_owned);
            a.usage_at = Some(now as u64 - 60);
            a
        };
        // En marcha: no.
        assert!(!needs_prime(
            &with_five(20.0, Some("2027-01-15T10:00:00Z")),
            now
        ));
        // Ya reiniciada, sin fecha y al 0 %, o sin ventana en la medida: sí.
        assert!(needs_prime(
            &with_five(20.0, Some("2027-01-15T07:00:00Z")),
            now
        ));
        assert!(needs_prime(&with_five(0.0, None), now));
        assert!(!needs_prime(&with_five(3.0, None), now));
        let mut none = with_five(0.0, None);
        none.usage.as_mut().unwrap().five_hour = None;
        assert!(
            !needs_prime(&none, now),
            "sin ventana de 5 h no hay nada que arrancar"
        );
        // Sin sesión válida, con una medida vieja o con la semana gastada: no.
        let mut a = with_five(0.0, None);
        a.relogin = true;
        assert!(!needs_prime(&a, now));
        let mut a = with_five(0.0, None);
        a.usage_at = Some(now as u64 - FRESH_S - 1);
        assert!(!needs_prime(&a, now));
        let mut a = acc(1, 0.0, 99.0, week);
        a.usage_at = Some(now as u64);
        a.usage
            .as_mut()
            .unwrap()
            .five_hour
            .as_mut()
            .unwrap()
            .resets_at = None;
        assert!(!needs_prime(&a, now));
        // La semana gastada, pero ya reiniciada: sí.
        let mut a = acc(1, 0.0, 99.0, "2027-01-15T07:00:00Z");
        a.usage_at = Some(now as u64);
        assert!(needs_prime(&a, now));
    }

    #[test]
    fn the_other_accounts_are_measured_just_after_their_window_resets() {
        let now = 1_800_000_000.0; // 2027-01-15T08:00:00Z
        let u = |resets: &str| acc(2, 50.0, 30.0, resets).usage.unwrap();
        // Se reinicia dentro de 5 min: se mide un minuto después.
        let soon = u("2027-01-15T08:05:00Z");
        assert_eq!(
            others_every(Some(&soon), now, true, None),
            Duration::from_secs(360)
        );
        // Sin arrancar ventanas, como siempre.
        assert_eq!(others_every(Some(&soon), now, false, None), OTHERS_EVERY);
        // Más tarde que la medida de siempre, o ya reiniciada: como siempre.
        let later = u("2027-01-15T10:00:00Z");
        assert_eq!(others_every(Some(&later), now, true, None), OTHERS_EVERY);
        let gone = u("2027-01-15T07:00:00Z");
        assert_eq!(others_every(Some(&gone), now, true, None), OTHERS_EVERY);
        assert_eq!(others_every(None, now, true, None), OTHERS_EVERY);
        // Justo encima: no menos de 30 s.
        let now_ish = u("2027-01-15T07:59:30Z");
        assert_eq!(
            others_every(Some(&now_ish), now - 60.0, true, None),
            Duration::from_secs(90)
        );
        let edge = u("2027-01-15T08:00:01Z");
        assert_eq!(
            others_every(Some(&edge), now + 0.5, true, None).as_secs_f64(),
            60.5
        );
        // Sin ventana en la medida, pero arrancada según las cabeceras de su arranque: igual.
        assert_eq!(
            others_every(None, now, true, Some(now + 300.0)),
            Duration::from_secs(360)
        );
        assert_eq!(
            others_every(Some(&later), now, true, Some(now + 300.0)),
            OTHERS_EVERY,
            "manda la medida"
        );
        assert_eq!(
            others_every(None, now, true, Some(now - 10.0)),
            OTHERS_EVERY
        );
    }

    #[test]
    fn three_primes_that_do_not_count_turn_it_off_for_a_day() {
        let now = 1_800_000_000u64;
        let mut inner = Inner {
            file: SavedFile {
                auto_switch: true,
                ..Default::default()
            },
            timing: Timing::default(),
        };
        assert!(prime_watch(&inner.file, 1, now));
        assert_eq!(prime_failed(&mut inner, 1, now), PrimeOff::Counted(1));
        // La siguiente prueba, en otra ventana.
        let next = inner.timing.prime_next[&1];
        assert!(next > Instant::now() + PRIME_FAILED_RETRY - Duration::from_secs(5));
        assert_eq!(prime_failed(&mut inner, 1, now), PrimeOff::Counted(2));
        assert_eq!(prime_failed(&mut inner, 1, now), PrimeOff::Account);
        assert!(!prime_watch(&inner.file, 1, now));
        assert!(prime_watch(&inner.file, 1, now + PRIME_OFF_S), "caduca");
        assert!(prime_watch(&inner.file, 2, now));
        // Si le pasa a otra, apagado para todas.
        for _ in 0..2 {
            prime_failed(&mut inner, 2, now);
        }
        assert_eq!(prime_failed(&mut inner, 2, now), PrimeOff::All);
        assert!(!prime_watch(&inner.file, 3, now));
        assert!(prime_watch(&inner.file, 3, now + PRIME_OFF_S));
        // Se guarda; el `prime_unsupported` de antes no se lee.
        let saved = serde_json::to_value(&inner.file).unwrap();
        assert_eq!(saved["prime_off"]["1"], now + PRIME_OFF_S);
        assert_eq!(saved["prime_off_all"], now + PRIME_OFF_S);
        let old: SavedFile = serde_json::from_value(
            serde_json::json!({"accounts": [], "auto_switch": true, "prime_unsupported": true}),
        )
        .unwrap();
        assert!(prime_watch(&old, 1, now));
        // Apagar y encender el cambio automático lo vuelve a probar.
        reset_auto(&mut inner, true);
        assert!(prime_watch(&inner.file, 1, now) && prime_watch(&inner.file, 3, now));
        assert!(inner.timing.prime_next.is_empty() && inner.timing.prime_fails.is_empty());
    }

    #[tokio::test]
    async fn a_prime_is_checked_with_the_next_normal_measure() {
        let (_dir, acc) = temp_accounts();
        let now = now_s();
        let future = crate::oauth::iso((now + 3600) as f64);
        let set = |five: Option<(f64, Option<String>)>, measured: u64| {
            let mut a = self::acc(1, 0.0, 10.0, &future);
            a.usage_at = Some(measured);
            let u = a.usage.as_mut().unwrap();
            match five {
                Some((pct, resets)) => {
                    let w = u.five_hour.as_mut().unwrap();
                    w.pct = Some(pct);
                    w.resets_at = resets;
                }
                None => u.five_hour = None,
            }
            a
        };
        let sent = now - 120;
        let state = |a: Saved| async {
            let mut inner = acc.inner.lock().await;
            inner.file.auto_switch = true;
            inner.file.accounts = vec![a];
            inner.timing.prime_check.insert(1, sent);
        };
        let fails = || async {
            let inner = acc.inner.lock().await;
            (
                inner.timing.prime_check.contains_key(&1),
                inner.timing.prime_fails.get(&1).copied().unwrap_or(0),
            )
        };
        // Una medida de menos de un minuto después no vale: se espera a la siguiente.
        state(set(None, sent + 30)).await;
        acc.check_primes().await;
        assert_eq!(fails().await, (true, 0));
        // Parada y sin gastar: no ha contado.
        state(set(None, now)).await;
        acc.check_primes().await;
        assert_eq!(fails().await, (false, 1));
        // Algo gastado y sin fecha: no se sabe, no cuenta.
        state(set(Some((2.0, None)), now)).await;
        acc.check_primes().await;
        assert_eq!(fails().await, (false, 1));
        // En marcha: ha arrancado, y la cuenta de fallos vuelve a cero.
        state(set(Some((0.0, Some(future.clone()))), now)).await;
        acc.check_primes().await;
        assert_eq!(fails().await, (false, 0));
        // Una cuenta que ya no está, o una comprobación sin medida en dos horas: se olvida.
        {
            let mut inner = acc.inner.lock().await;
            inner.timing.prime_check.insert(7, sent);
            inner.timing.prime_check.insert(1, now - PRIME_CHECK_S - 1);
            inner.file.accounts[0].usage_at = Some(now - PRIME_CHECK_S - 10);
        }
        acc.check_primes().await;
        assert!(acc.inner.lock().await.timing.prime_check.is_empty());
    }

    /// El arranque de la activa va con el token de Claude y nunca lo renueva; el de las demás,
    /// con el suyo guardado. Contra un `/v1/messages` de prueba (y nada de lo de aquí llega a
    /// Claude: `live_oauth` se le pasa).
    #[tokio::test]
    async fn the_active_account_is_primed_with_claudes_token_and_never_renews_it() {
        let (url, seen) =
            crate::oauth::tests::fake_messages(|_| (401, serde_json::json!({}), None)).await;
        let (_dir, mut acc) = temp_accounts();
        Arc::get_mut(&mut acc).unwrap().prime_url = url;
        let far = oauth::now_ms() + 86_400_000;
        {
            let mut inner = acc.inner.lock().await;
            inner.file.auto_switch = true;
            inner.file.accounts = vec![self::acc(1, 0.0, 0.0, "2027-01-20T00:00:00Z")];
        }
        let claude =
            serde_json::json!({"accessToken": "tok-claude", "refreshToken": "r", "expiresAt": far});
        // 401: no se renueva (sin guardar nada ni volver a probar enseguida).
        assert!(!acc.prime_with(1, true, Some(&claude)).await);
        {
            let s = seen.lock().unwrap();
            assert_eq!(s.len(), 1);
            assert_eq!(s[0].0["authorization"], "Bearer tok-claude");
        }
        assert!(acc.load_creds(1).is_none());
        let inner = acc.inner.lock().await;
        assert!(inner.timing.prime_next[&1] > Instant::now());
        assert_eq!(
            inner.timing.prime_failing[&1], "la sesión no vale",
            "lo renueva Claude"
        );
        drop(inner);
        // A punto de caducar: ni se pide nada (la renueva Claude, o su medida).
        acc.inner.lock().await.timing.prime_next.clear();
        let old =
            serde_json::json!({"accessToken": "tok-claude", "refreshToken": "r", "expiresAt": 1});
        assert!(!acc.prime_with(1, true, Some(&old)).await);
        assert_eq!(seen.lock().unwrap().len(), 1);
        // Bien: queda por comprobar.
        let (url, seen) =
            crate::oauth::tests::fake_messages(|_| (200, serde_json::json!({}), None)).await;
        Arc::get_mut(&mut acc).unwrap().prime_url = url;
        assert!(acc.prime_with(1, true, Some(&claude)).await);
        assert_eq!(
            seen.lock().unwrap()[0].0["authorization"],
            "Bearer tok-claude"
        );
        assert!(acc.inner.lock().await.timing.prime_check.contains_key(&1));
        // Otra cuenta, con su token guardado (que no caduca: no se renueva).
        {
            let mut inner = acc.inner.lock().await;
            inner
                .file
                .accounts
                .push(self::acc(2, 0.0, 0.0, "2027-01-20T00:00:00Z"));
        }
        acc.save_creds(
            2,
            &serde_json::json!({"accessToken": "tok-2", "refreshToken": "r2", "expiresAt": far}),
        )
        .unwrap();
        assert!(acc.prime_with(2, false, Some(&claude)).await);
        assert_eq!(seen.lock().unwrap()[1].0["authorization"], "Bearer tok-2");
        // Si entretanto ha pasado a ser la de Claude, ni se renueva ni se pide nada.
        std::fs::write(
            _dir.path().join(".claude.json"),
            r#"{"oauthAccount": {"accountUuid": "u2"}}"#,
        )
        .unwrap();
        acc.inner.lock().await.timing.prime_next.clear();
        assert!(!acc.prime_with(2, false, Some(&claude)).await);
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(acc.inner.lock().await.timing.prime_next[&2] > Instant::now());
    }

    /// Si la respuesta al arranque trae el reinicio de 5 h, ha arrancado: sin esperar a la
    /// medida, y sin volver a probar hasta pasado ese reinicio. Sin él, lo dice la medida.
    #[tokio::test]
    async fn a_prime_whose_headers_bring_the_reset_counts_as_started() {
        let (url, _) = crate::oauth::tests::fake_messages_with(|_| {
            let reset = (oauth::now_ms() / 1000 + 3 * 3600).to_string();
            (
                200,
                serde_json::json!({}),
                vec![
                    ("anthropic-ratelimit-unified-5h-reset".into(), reset),
                    (
                        "anthropic-ratelimit-unified-5h-status".into(),
                        "allowed".into(),
                    ),
                    ("set-cookie".into(), "sesion=secreta".into()),
                ],
            )
        })
        .await;
        let (_dir, mut acc) = temp_accounts();
        Arc::get_mut(&mut acc).unwrap().prime_url = url;
        let far = oauth::now_ms() + 86_400_000;
        {
            let mut inner = acc.inner.lock().await;
            inner.file.auto_switch = true;
            inner.file.accounts = vec![self::acc(1, 0.0, 0.0, "2027-01-20T00:00:00Z")];
            inner.timing.prime_fails.insert(1, 2);
        }
        let claude = serde_json::json!({"accessToken": "t", "expiresAt": far});
        assert!(acc.prime_with(1, true, Some(&claude)).await);
        {
            let inner = acc.inner.lock().await;
            assert!(!inner.timing.prime_check.contains_key(&1));
            assert!(!inner.timing.prime_fails.contains_key(&1));
            let reset = inner.timing.primed[&1];
            assert!((reset - (now_s() + 3 * 3600) as f64).abs() < 5.0);
            assert!(
                inner.timing.prime_next[&1] > Instant::now() + Duration::from_secs(3 * 3600 + 30)
            );
        }
        // Sin cabeceras: lo comprueba la medida siguiente, como siempre.
        let (url, _) =
            crate::oauth::tests::fake_messages(|_| (200, serde_json::json!({}), None)).await;
        Arc::get_mut(&mut acc).unwrap().prime_url = url;
        acc.inner.lock().await.timing.prime_next.clear();
        acc.inner.lock().await.timing.primed.clear();
        assert!(acc.prime_with(1, true, Some(&claude)).await);
        let inner = acc.inner.lock().await;
        assert!(inner.timing.prime_check.contains_key(&1));
        assert!(!inner.timing.primed.contains_key(&1));
        assert!(inner.timing.prime_next[&1] <= Instant::now() + PRIME_RETRY);
    }

    #[test]
    fn the_prime_log_line_has_only_the_limit_headers() {
        let p = oauth::Primed {
            model: "claude-haiku-5-5",
            limits: vec![
                (
                    "anthropic-ratelimit-unified-5h-reset".into(),
                    "1800003600".into(),
                ),
                (
                    "anthropic-ratelimit-unified-status".into(),
                    "allowed".into(),
                ),
            ],
            five_hour_reset: Some(1_800_003_600.0),
        };
        assert_eq!(
            prime_said(4, &p),
            "nido: arranque de la ventana de 5 h de la cuenta 4 (claude-haiku-5-5): \
             anthropic-ratelimit-unified-5h-reset=1800003600, anthropic-ratelimit-unified-status=allowed"
        );
        let none = oauth::Primed {
            limits: vec![],
            five_hour_reset: None,
            ..p
        };
        assert_eq!(
            prime_said(12, &none),
            "nido: arranque de la ventana de 5 h de la cuenta 12 (claude-haiku-5-5): sin cabeceras de límite"
        );
    }

    #[tokio::test]
    async fn a_refused_prime_counts_as_one_that_does_not_count() {
        let (url, _) =
            crate::oauth::tests::fake_messages(|_| (403, serde_json::json!({}), None)).await;
        let (_dir, mut acc) = temp_accounts();
        Arc::get_mut(&mut acc).unwrap().prime_url = url;
        let far = oauth::now_ms() + 86_400_000;
        acc.inner.lock().await.file.accounts = vec![self::acc(1, 0.0, 0.0, "2027-01-20T00:00:00Z")];
        let claude = serde_json::json!({"accessToken": "t", "expiresAt": far});
        assert!(!acc.prime_with(1, true, Some(&claude)).await);
        let inner = acc.inner.lock().await;
        assert_eq!(inner.timing.prime_fails[&1], 1);
        assert!(
            inner.timing.prime_next[&1]
                > Instant::now() + PRIME_FAILED_RETRY - Duration::from_secs(5)
        );
    }

    #[test]
    fn next_account_skips_spent_ones_and_breaks_ties_by_number() {
        let now = 1_800_000_000.0;
        let r = "2027-01-16T00:00:00Z";
        let mut list = vec![
            acc(1, 99.0, 50.0, r),
            acc(2, 10.0, 99.2, r),
            acc(3, 20.0, 30.0, r),
            acc(5, 0.0, 0.0, r),
        ];
        assert_eq!(next_account(&list, 1, &[], now), Some(3), "la 2 va agotada");
        assert_eq!(next_account(&list, 3, &[], now), Some(5));
        assert_eq!(next_account(&list, 5, &[], now), Some(3));
        assert_eq!(
            next_account(&list, 1, &[3], now),
            Some(5),
            "la 3 falló hace poco"
        );
        list[3].relogin = true;
        assert_eq!(next_account(&list, 3, &[], now), None, "no queda ninguna");
        // Sin dato de uso, también vale.
        list.push(Saved {
            number: 9,
            uuid: "u9".into(),
            ..Default::default()
        });
        assert_eq!(next_account(&list, 3, &[], now), Some(9));
    }

    #[test]
    fn next_account_spends_first_the_week_that_resets_soonest() {
        let now = 1_800_000_000.0; // 2027-01-15T08:00:00Z
        let list = vec![
            acc(1, 99.0, 50.0, "2027-01-16T00:00:00Z"),
            acc(2, 10.0, 10.0, "2027-01-20T00:00:00Z"),
            acc(3, 10.0, 10.0, "2027-01-17T00:00:00Z"),
            // Su semana ya se reinició: no se sabe cuándo será la próxima, al final.
            acc(4, 10.0, 10.0, "2027-01-01T00:00:00Z"),
            Saved {
                number: 5,
                uuid: "u5".into(),
                ..Default::default()
            },
        ];
        assert_eq!(next_account(&list, 1, &[], now), Some(3));
        assert_eq!(next_account(&list, 1, &[3], now), Some(2));
        assert_eq!(
            next_account(&list, 1, &[2, 3], now),
            Some(4),
            "sin dato, por número"
        );
        assert_eq!(next_account(&list, 3, &[], now), Some(2), "la 1 va agotada");
    }

    #[test]
    fn auto_moves_early_to_an_account_whose_week_is_about_to_reset() {
        let now = 1_800_000_000.0; // 2027-01-15T08:00:00Z
        let soon = "2027-01-15T20:00:00Z"; // dentro de 12 h
        let mut list = vec![
            acc(1, 30.0, 40.0, "2027-01-19T00:00:00Z"),
            acc(2, 10.0, 70.0, soon),
            acc(3, 5.0, 10.0, "2027-01-18T00:00:00Z"),
        ];
        for a in &mut list {
            a.usage_at = Some(now as u64 - 10);
        }
        let ok = AutoInput {
            may_expire: true,
            ..input(&list, now)
        };
        let resets = crate::oauth::ts(soon).unwrap();
        assert!(matches!(
            auto_decision(&ok),
            Decision::Switch { to: 2, why: Why::Expiring { resets_at, left } }
                if resets_at == resets && (left - 30.0).abs() < 1e-9
        ));
        // Como mucho uno cada 30 min.
        assert_eq!(auto_decision(&input(&list, now)), Decision::Stay);
        // Con menos de un 20 % sin gastar, no compensa.
        let mut few = list.clone();
        few[1] = acc(2, 10.0, 85.0, soon);
        few[1].usage_at = Some(now as u64 - 10);
        let i = AutoInput {
            may_expire: true,
            ..input(&few, now)
        };
        assert_eq!(auto_decision(&i), Decision::Stay);
        // Sin uso de sobra en la ventana de 5 h (desde el 80 %), tampoco.
        let mut busy = list.clone();
        busy[1] = acc(2, 85.0, 70.0, soon);
        busy[1].usage_at = Some(now as u64 - 10);
        let i = AutoInput {
            may_expire: true,
            ..input(&busy, now)
        };
        assert_eq!(auto_decision(&i), Decision::Stay);
        // Si la activa reinicia antes, se queda en ella.
        let mut first = list.clone();
        first[0] = acc(1, 30.0, 40.0, "2027-01-15T12:00:00Z");
        first[0].usage_at = Some(now as u64 - 10);
        let i = AutoInput {
            may_expire: true,
            ..input(&first, now)
        };
        assert_eq!(auto_decision(&i), Decision::Stay);
        // A más de 24 h, tampoco.
        let mut later = list.clone();
        later[1] = acc(2, 10.0, 70.0, "2027-01-16T09:00:00Z");
        later[1].usage_at = Some(now as u64 - 10);
        let i = AutoInput {
            may_expire: true,
            ..input(&later, now)
        };
        assert_eq!(auto_decision(&i), Decision::Stay);
        // Con un dato viejo de la otra, no se fía.
        let mut stale = list.clone();
        stale[1].usage_at = Some(now as u64 - FRESH_S - 1);
        let i = AutoInput {
            may_expire: true,
            ..input(&stale, now)
        };
        assert_eq!(auto_decision(&i), Decision::Stay);
        // El límite de la activa manda: cambio normal, a la que antes reinicia.
        let mut full = list.clone();
        full[0] = acc(1, 99.0, 40.0, "2027-01-19T00:00:00Z");
        full[0].usage_at = Some(now as u64 - 10);
        let i = AutoInput {
            may_expire: true,
            ..input(&full, now)
        };
        assert_eq!(
            auto_decision(&i),
            Decision::Switch {
                to: 2,
                why: Why::Limit { pct: 99.0 }
            }
        );
    }

    /// Una cuenta medida hace 10 s, con su ventana de 5 h y su semana por separado.
    fn acc5(
        number: u32,
        five: f64,
        five_reset: &str,
        week: f64,
        week_reset: &str,
        now: f64,
    ) -> Saved {
        let mut a = acc(number, five, week, week_reset);
        let u = a.usage.as_mut().unwrap();
        u.five_hour.as_mut().unwrap().resets_at = Some(five_reset.to_owned());
        a.usage_at = Some(now as u64 - 10);
        a
    }

    /// El caso real: la activa (4) con la ventana de 5 h al 82 % hasta las 21:49; la 2, al 65 %
    /// y reiniciándose en 12 min (18:30), con la semana al 81 %. Ese 35 % se pierde: se pasa a la
    /// 2. Son las 18:18.
    fn spend_5h_case(now: f64) -> Vec<Saved> {
        vec![
            acc5(
                4,
                82.0,
                "2027-01-15T21:49:00Z",
                62.0,
                "2027-01-20T09:00:00Z",
                now,
            ),
            acc5(
                2,
                65.0,
                "2027-01-15T18:30:00Z",
                81.0,
                "2027-01-18T09:00:00Z",
                now,
            ),
            // Semana que reinicia antes que la de la 2, pero sin ventana de 5 h que perder.
            acc5(
                3,
                10.0,
                "2027-01-15T22:00:00Z",
                20.0,
                "2027-01-17T09:00:00Z",
                now,
            ),
        ]
    }

    #[test]
    fn auto_moves_early_to_an_account_whose_5h_window_is_about_to_reset() {
        let now = crate::oauth::ts("2027-01-15T18:18:00Z").unwrap();
        let list = spend_5h_case(now);
        let at = |list: &[Saved], may_expire: bool| {
            auto_decision(&AutoInput {
                active: 4,
                may_expire,
                ..input(list, now)
            })
        };
        let resets = crate::oauth::ts("2027-01-15T18:30:00Z").unwrap();
        assert!(matches!(
            at(&list, true),
            Decision::Switch { to: 2, why: Why::Expiring5h { resets_at, left } }
                if resets_at == resets && (left - 35.0).abs() < 1e-9
        ));
        assert_eq!(
            Why::Expiring5h {
                resets_at: 0.0,
                left: 0.0
            }
            .name(),
            "expiring_5h"
        );
        // Dentro de los 30 min del último cambio, no.
        assert_eq!(at(&list, false), Decision::Stay);
        let with = |n: usize, a: Saved| {
            let mut l = list.clone();
            l[n] = a;
            l
        };
        // Con menos de un 10 % sin gastar, no compensa.
        let few = with(
            1,
            acc5(
                2,
                95.0,
                "2027-01-15T18:30:00Z",
                81.0,
                "2027-01-18T09:00:00Z",
                now,
            ),
        );
        assert_eq!(at(&few, true), Decision::Stay);
        // Se reinicia dentro de más de 60 min: aún hay tiempo.
        let later = with(
            1,
            acc5(
                2,
                65.0,
                "2027-01-15T19:30:00Z",
                81.0,
                "2027-01-18T09:00:00Z",
                now,
            ),
        );
        assert_eq!(at(&later, true), Decision::Stay);
        // La ventana de la activa se reinicia antes: lo suyo se pierde antes.
        let first = with(
            0,
            acc5(
                4,
                82.0,
                "2027-01-15T18:25:00Z",
                62.0,
                "2027-01-20T09:00:00Z",
                now,
            ),
        );
        assert_eq!(at(&first, true), Decision::Stay);
        // La semana de la otra (o la de un modelo) ya al límite.
        let week = with(
            1,
            acc5(
                2,
                65.0,
                "2027-01-15T18:30:00Z",
                99.0,
                "2027-01-18T09:00:00Z",
                now,
            ),
        );
        assert_eq!(at(&week, true), Decision::Stay);
        let mut model = list.clone();
        model[1]
            .usage
            .as_mut()
            .unwrap()
            .models
            .push(crate::oauth::Window {
                name: Some("Fable".into()),
                pct: Some(99.5),
                resets_at: Some("2027-01-18T09:00:00Z".into()),
                expected_pct: None,
                ahead_of_pace: None,
                will_last_to_reset: None,
                projected_exhaustion_at: None,
            });
        assert_eq!(at(&model, true), Decision::Stay);
        // Con un dato viejo de la otra, no se fía.
        let mut stale = list.clone();
        stale[1].usage_at = Some(now as u64 - FRESH_S - 1);
        assert_eq!(at(&stale, true), Decision::Stay);
        // Ni si no se puede pasar a ella.
        let i = AutoInput {
            active: 4,
            may_expire: true,
            skip: &[2],
            ..input(&list, now)
        };
        assert_eq!(auto_decision(&i), Decision::Stay);
        let mut relogin = list.clone();
        relogin[1].relogin = true;
        assert_eq!(at(&relogin, true), Decision::Stay);
        // Sin dato de la activa, sí.
        let mut unknown = list.clone();
        unknown[0].usage_at = Some(now as u64 - FRESH_S - 1);
        assert!(matches!(
            at(&unknown, true),
            Decision::Switch {
                to: 2,
                why: Why::Expiring5h { .. }
            }
        ));
        // Antes que el cambio por la semana: si los dos valen, el de 5 h (caduca antes).
        let mut both = list.clone();
        both.push(acc5(
            5,
            10.0,
            "2027-01-15T22:30:00Z",
            30.0,
            "2027-01-16T00:00:00Z",
            now,
        ));
        assert!(matches!(
            at(&both, true),
            Decision::Switch {
                to: 2,
                why: Why::Expiring5h { .. }
            }
        ));
        both.remove(1);
        assert!(matches!(
            at(&both, true),
            Decision::Switch {
                to: 5,
                why: Why::Expiring { .. }
            }
        ));
        // Si varias valen, la que antes se reinicia.
        let mut two = list.clone();
        two.push(acc5(
            6,
            50.0,
            "2027-01-15T18:20:00Z",
            10.0,
            "2027-01-19T09:00:00Z",
            now,
        ));
        assert!(matches!(
            at(&two, true),
            Decision::Switch {
                to: 6,
                why: Why::Expiring5h { .. }
            }
        ));
        // La activa al límite: manda el cambio normal, que ya elige la 2.
        let full = with(
            0,
            acc5(
                4,
                99.0,
                "2027-01-15T21:49:00Z",
                62.0,
                "2027-01-20T09:00:00Z",
                now,
            ),
        );
        assert_eq!(
            at(&full, true),
            Decision::Switch {
                to: 2,
                why: Why::Limit { pct: 99.0 }
            }
        );
    }

    #[test]
    fn next_account_spends_first_a_5h_window_about_to_reset() {
        let now = crate::oauth::ts("2027-01-15T18:18:00Z").unwrap();
        let list = spend_5h_case(now);
        // La 3 reinicia antes su semana, pero la 2 pierde su ventana de 5 h en 12 min.
        assert_eq!(next_account(&list, 4, &[], now), Some(2));
        // Sin eso, por la semana.
        let mut few = list.clone();
        few[1] = acc5(
            2,
            95.0,
            "2027-01-15T18:30:00Z",
            81.0,
            "2027-01-18T09:00:00Z",
            now,
        );
        assert_eq!(next_account(&few, 4, &[], now), Some(3));
        let mut later = list.clone();
        later[1] = acc5(
            2,
            65.0,
            "2027-01-15T19:30:00Z",
            81.0,
            "2027-01-18T09:00:00Z",
            now,
        );
        assert_eq!(next_account(&later, 4, &[], now), Some(3));
        let mut stale = list.clone();
        stale[1].usage_at = Some(now as u64 - FRESH_S - 1);
        assert_eq!(next_account(&stale, 4, &[], now), Some(3));
        // Varias: la que antes la reinicia.
        let mut two = list.clone();
        two.push(acc5(
            6,
            50.0,
            "2027-01-15T18:50:00Z",
            10.0,
            "2027-01-19T09:00:00Z",
            now,
        ));
        assert_eq!(next_account(&two, 4, &[], now), Some(2));
        assert_eq!(next_account(&two, 4, &[2], now), Some(6));
    }

    #[test]
    fn adopt_adds_once_and_keeps_numbers() {
        let mut f = SavedFile::default();
        f.accounts.push(Saved {
            number: 7,
            uuid: "u7".into(),
            email: "x@example.com".into(),
            ..Default::default()
        });
        let id = serde_json::json!({"accountUuid": "u1", "emailAddress": "ana@example.com", "organizationUuid": "o1"});
        assert_eq!(adopt(&mut f, &id), Some((8, true)));
        assert_eq!(adopt(&mut f, &id), Some((8, false)));
        assert_eq!(f.accounts.len(), 2);
        let id7 = serde_json::json!({"accountUuid": "u7", "emailAddress": "nuevo@example.com"});
        assert_eq!(adopt(&mut f, &id7), Some((7, true)));
        assert_eq!(f.accounts[0].email, "nuevo@example.com");
    }

    #[test]
    fn imports_cswap_accounts() {
        use base64::Engine;
        let home = std::env::temp_dir().join(format!("nido-cswap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let root = home.join(".claude-swap-backup");
        std::fs::create_dir_all(root.join("configs")).unwrap();
        std::fs::create_dir_all(root.join("credentials")).unwrap();
        std::fs::write(
            root.join("sequence.json"),
            r#"{"accounts":{"2":{"email":"ana@example.com","uuid":"u2","organizationUuid":"o2","organizationName":"Ana"},
                            "5":{"email":"luis@example.com","uuid":"u5","organizationUuid":"o5"}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("configs/.claude-config-2-ana@example.com.json"),
            r#"{"theme":"x","oauthAccount":{"accountUuid":"u2","emailAddress":"ana@example.com","displayName":"Ana"}}"#,
        )
        .unwrap();
        let creds = base64::engine::general_purpose::STANDARD
            .encode(r#"{"claudeAiOauth":{"accessToken":"a2","refreshToken":"r2","expiresAt":1}}"#);
        std::fs::write(root.join("credentials/.creds-2-ana@example.com.enc"), creds).unwrap();
        let data = home.join("data");
        let acc = Accounts::new(&home, &data);
        let mut inner = Inner {
            file: SavedFile::default(),
            timing: Timing::default(),
        };
        // La 5 es la activa: sin sesión guardada, pero apuntada.
        let live = serde_json::json!({"accountUuid": "u5", "organizationUuid": "o5"});
        assert_eq!(acc.import_cswap(&mut inner, &home, Some(&live)), 2);
        let two = inner.file.accounts.iter().find(|a| a.number == 2).unwrap();
        assert_eq!(two.identity["displayName"], "Ana");
        assert!(!two.relogin);
        assert_eq!(acc.load_creds(2).unwrap()["refreshToken"], "r2");
        let five = inner.file.accounts.iter().find(|a| a.number == 5).unwrap();
        assert!(!five.relogin);
        assert!(acc.load_creds(5).is_none());
        // Una segunda vez no repite nada.
        assert_eq!(acc.import_cswap(&mut inner, &home, Some(&live)), 0);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// El mismo usuario (el mismo correo) en dos organizaciones: dos cuentas.
    fn two_orgs() -> SavedFile {
        let mut f = SavedFile::default();
        for (number, org, name) in [(2, "o-empresa", "Empresa"), (12, "o-personal", "Personal")] {
            f.accounts.push(Saved {
                number,
                uuid: "u1".into(),
                email: "ana@example.com".into(),
                org_uuid: Some(org.into()),
                organization: Some(name.into()),
                identity: serde_json::json!({
                    "accountUuid": "u1", "emailAddress": "ana@example.com",
                    "organizationUuid": org, "organizationName": name,
                }),
                ..Default::default()
            });
        }
        f
    }

    #[test]
    fn the_same_user_in_two_organizations_is_two_accounts() {
        let f = two_orgs();
        let id = |org: &str| serde_json::json!({"accountUuid": "u1", "organizationUuid": org});
        assert_eq!(number_of(&f.accounts, Some(&id("o-empresa"))), Some(2));
        assert_eq!(number_of(&f.accounts, Some(&id("o-personal"))), Some(12));
        assert_eq!(number_of(&f.accounts, Some(&id("o-otra"))), None);
        // Sin organización no se sabe cuál de las dos es.
        let bare = serde_json::json!({"accountUuid": "u1"});
        assert_eq!(number_of(&f.accounts, Some(&bare)), None);
        assert_eq!(number_of(&f.accounts, None), None);
    }

    #[test]
    fn an_account_saved_without_organization_still_matches_if_it_is_the_only_one() {
        let mut f = SavedFile::default();
        f.accounts.push(Saved {
            number: 4,
            uuid: "u1".into(),
            ..Default::default()
        });
        let id = serde_json::json!({"accountUuid": "u1", "organizationUuid": "o1"});
        assert_eq!(number_of(&f.accounts, Some(&id)), Some(4));
        // Con otra ya en esa organización, gana la suya.
        f.accounts.push(Saved {
            number: 5,
            uuid: "u1".into(),
            org_uuid: Some("o1".into()),
            ..Default::default()
        });
        assert_eq!(number_of(&f.accounts, Some(&id)), Some(5));
    }

    #[test]
    fn adopt_keeps_each_organization_apart() {
        let mut f = two_orgs();
        let personal = f.accounts[1].identity.clone();
        // Claude completa la identidad de la personal: solo cambia la 12.
        let mut fuller = personal.clone();
        fuller["displayName"] = "Ana".into();
        assert_eq!(adopt(&mut f, &fuller), Some((12, true)));
        assert_eq!(f.accounts[0].identity["organizationUuid"], "o-empresa");
        assert!(f.accounts[0].identity.get("displayName").is_none());
        assert_eq!(f.accounts[1].identity["displayName"], "Ana");
        // Una tercera organización es una cuenta nueva.
        let other = serde_json::json!({"accountUuid": "u1", "emailAddress": "ana@example.com", "organizationUuid": "o-otra"});
        assert_eq!(adopt(&mut f, &other), Some((13, true)));
        // Sin organización y con varias: no se apunta nada.
        let bare = serde_json::json!({"accountUuid": "u1", "emailAddress": "ana@example.com"});
        assert_eq!(adopt(&mut f, &bare), None);
        assert_eq!(f.accounts.len(), 3);
    }

    #[test]
    fn an_email_with_several_accounts_needs_the_number() {
        let mut f = two_orgs();
        let e = Accounts::find(&f, "ana@example.com").unwrap_err();
        assert!(e.contains("2, 12"), "{e}");
        assert_eq!(Accounts::find(&f, "12").unwrap().number, 12);
        assert!(Accounts::find(&f, "7").is_err());
        f.accounts[0].alias = Some("trabajo".into());
        assert_eq!(Accounts::find(&f, "trabajo").unwrap().number, 2);
        f.accounts.remove(0);
        assert_eq!(Accounts::find(&f, "ANA@example.com").unwrap().number, 12);
    }

    #[tokio::test]
    async fn only_the_account_of_claudes_organization_is_active() {
        let home = std::env::temp_dir().join(format!("nido-orgs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let data = home.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join("accounts.json"),
            serde_json::to_vec(&two_orgs()).unwrap(),
        )
        .unwrap();
        let acc = Accounts::new(&home, &data);
        acc.redraw(Some(2)).await;
        let active: Vec<u32> = acc
            .view()
            .accounts
            .iter()
            .filter(|a| a.active)
            .map(|a| a.number)
            .collect();
        assert_eq!(active, vec![2]);
        let _ = std::fs::remove_dir_all(&home);
    }
}
