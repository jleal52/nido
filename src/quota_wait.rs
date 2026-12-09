//! Esperar a que haya cupo (`wait_quota`): una sesión que se para porque se le acaba el uso lo
//! dice antes, y nido la despierta una vez cuando la cuenta activa de su equipo vuelve a tener
//! cupo (se reinicia la ventana que estaba al límite, o se pasa a otra cuenta con cupo, sola o a
//! mano). Una espera por sesión, en `<datos>/quota_waits.json`, en el equipo de la sesión.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::accounts::Quota;
use crate::inbox::{Msg, Notice, Refusal};
use crate::server::AppState;
use crate::subscriptions::Snap;

/// Sin cambiar de cuenta ni reiniciarse su ventana, se despierta si lo más gastado baja al menos
/// esto (puntos) desde lo que se midió al apuntarla.
pub const DROP_PCT: f64 = 10.0;
/// Lo que se espera a que `resume_limited` retome una sesión parada por el límite tras un cambio
/// de cuenta antes de despertarla igual (la cuenta cambió fuera de nido, o no pudo).
pub const HANDOFF_MS: u64 = 2 * 60 * 1000;
/// Lo más largo que se guarda de la nota de la sesión (caracteres).
pub const NOTE_MAX: usize = 1000;

/// Una sesión que espera a que haya cupo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wait {
    pub session: String,
    /// Lo que dejó dicho para cuando la despierten.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Cuándo se apuntó (ms desde 1970).
    pub since: u64,
    /// La cuenta activa al apuntarla (o la primera que se supo después).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<u32>,
    /// Lo más gastado de esa cuenta al apuntarla (o en su primera medida después) y cuándo se
    /// reiniciaba esa ventana (segundos desde 1970).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<f64>,
    /// El fin de turno (`finished` del registro) de cuando se la vio parada por primera vez tras
    /// apuntarla: el turno en el que llamó a `wait_quota` acaba después, y no cuenta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_at: Option<u64>,
    /// Desde cuándo (ms) se le deja a `resume_limited`: tras un cambio de cuenta se había parado
    /// por el límite, y la retoma él (y entonces la olvida). Si no lo hace en
    /// [`HANDOFF_MS`], se la despierta igual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed: Option<u64>,
}

impl Wait {
    /// Una espera nueva de `session`, con la cuenta activa de ahora (`q`).
    pub fn new(session: &str, note: Option<&str>, since: u64, q: Option<&Quota>) -> Self {
        let note = note
            .map(|n| n.trim().chars().take(NOTE_MAX).collect::<String>())
            .filter(|n| !n.is_empty());
        Self {
            session: session.to_owned(),
            note,
            since,
            account: q.map(|q| q.number),
            used: q.and_then(|q| q.used),
            resets_at: q.and_then(|q| q.used.and(q.resets_at)),
            idle_at: None,
            handed: None,
        }
    }

    /// Apunta lo que se sabe ahora de la cuenta activa (`q`) y dice si toca despertarla: con
    /// cupo, y la cuenta es otra que al apuntarla, o la ventana que estaba más gastada se ha
    /// reiniciado (hay una medida de después de su reinicio), o lo más gastado ha bajado al
    /// menos [`DROP_PCT`]. Con el mismo uso, no: una sesión que se paró al 95 % no se despierta
    /// para volver a pararse. Sin saber la cuenta o su uso al apuntarla, la primera medida que
    /// se sepa hace de la de entonces.
    pub fn check(&mut self, q: Option<&Quota>) -> bool {
        let Some(q) = q else { return false };
        let account = *self.account.get_or_insert(q.number);
        if account != q.number {
            return q.room == Some(true);
        }
        let Some(used) = self.used else {
            if q.used.is_some() {
                self.used = q.used;
                self.resets_at = q.resets_at;
            }
            return false;
        };
        if q.room != Some(true) {
            return false;
        }
        let reset = self
            .resets_at
            .zip(q.measured_at)
            .is_some_and(|(r, m)| m as f64 >= r);
        let dropped = q.used.is_some_and(|now| now <= used - DROP_PCT);
        reset || dropped
    }

    /// Lo que se sabe de la sesión ahora: `busy`, su Claude trabaja; `finished`, su último fin
    /// de turno según el registro. La primera vez que se la ve sin trabajar tras apuntarla es la
    /// línea base (el turno en el que la llamó acaba después, y no cuenta). Devuelve si desde la
    /// línea base ha acabado otro turno (aunque sea uno corto entre dos vueltas): hay que mirar
    /// qué lo empezó (ver [`forgets`]) y luego [`Self::turn_seen`].
    pub fn turn_ended(&mut self, busy: bool, finished: u64) -> bool {
        if busy {
            return false;
        }
        match self.idle_at {
            None => {
                self.idle_at = Some(finished);
                false
            }
            Some(base) => finished > base,
        }
    }

    /// Ya se miró el turno que acabó en `finished`.
    pub fn turn_seen(&mut self, finished: u64) {
        self.idle_at = Some(finished);
    }

    /// Ya se ha parado tras apuntarla: se la puede despertar.
    pub fn stopped(&self) -> bool {
        self.idle_at.is_some()
    }
}

/// Qué empezó un turno de la sesión, según su transcripción.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// El usuario le escribió (en su caja, también mientras trabajaba).
    Human,
    /// Un mensaje de otra sesión o un aviso de nido (por el channel o entre sesiones).
    Message,
    /// Su propio trabajo: acabó una tarea en segundo plano, o Claude siguió solo.
    Own,
}

/// Lo que empezó turnos en la conversación principal desde `since` (ms): si el usuario le
/// escribió alguna vez, y qué empezó el último. Las respuestas (a una pregunta, a un permiso, el
/// resultado de una herramienta) no empiezan turnos.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Activity {
    pub human: bool,
    pub last: Option<Origin>,
}

/// Qué empezó el turno de esta línea de la transcripción, si empezó uno.
fn origin(v: &serde_json::Value) -> Option<Origin> {
    // De un subagente, o el resumen que pone Claude Code al compactar la conversación (no lo
    // escribió nadie).
    let yes = |k: &str| v[k].as_bool() == Some(true);
    if yes("isSidechain") || yes("isCompactSummary") || yes("isVisibleInTranscriptOnly") {
        return None;
    }
    let by_kind = |k: &str| match k {
        "human" => Some(Origin::Human),
        "channel" | "peer" | "coordinator" => Some(Origin::Message),
        _ => Some(Origin::Own),
    };
    let by_text = |t: &str| {
        let t = t.trim_start();
        if t.starts_with("<channel") || t.starts_with("<cross-session-message") {
            Some(Origin::Message)
        } else if t.starts_with("<task-notification") {
            Some(Origin::Own)
        } else if t.starts_with("[Request interrupted") {
            None
        } else {
            Some(Origin::Human)
        }
    };
    match v["type"].as_str()? {
        "user" => {
            let content = &v["message"]["content"];
            let text = match content {
                Value::String(t) => t.clone(),
                Value::Array(parts) => {
                    if parts.iter().any(|p| p["type"] == "tool_result") {
                        return None;
                    }
                    parts
                        .iter()
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                }
                _ => return None,
            };
            if let Some(k) = v["origin"]["kind"].as_str() {
                return by_kind(k);
            }
            if v["promptSource"] == "typed" {
                return Some(Origin::Human);
            }
            if v["isMeta"].as_bool() == Some(true) {
                return None;
            }
            by_text(&text)
        }
        "attachment" if v["attachment"]["type"] == "queued_command" => {
            let a = &v["attachment"];
            if let Some(k) = a["origin"]["kind"].as_str() {
                return by_kind(k);
            }
            if a["commandMode"] == "task-notification" {
                return Some(Origin::Own);
            }
            by_text(a["prompt"].as_str().unwrap_or_default())
        }
        _ => None,
    }
}

/// [`Activity`] de las líneas de una transcripción (`text`) desde `since` (ms; las que no dicen
/// su hora no cuentan).
pub fn activity(text: &str, since: u64) -> Activity {
    let mut out = Activity::default();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let after = v["timestamp"]
            .as_str()
            .and_then(crate::oauth::ts)
            .is_some_and(|t| t * 1000.0 > since as f64);
        if !after {
            continue;
        }
        if let Some(o) = origin(&v) {
            out.human |= o == Origin::Human;
            out.last = Some(o);
        }
    }
    out
}

/// Cuánto del final de la transcripción se mira.
const TAIL: u64 = 1024 * 1024;

/// [`activity`] del final de la transcripción `path`, y si se paró por el límite de uso.
fn read_activity(path: &Path, since: u64) -> (Activity, bool) {
    use std::io::{Read, Seek, SeekFrom};
    let mut text = String::new();
    if let Ok(mut f) = std::fs::File::open(path) {
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let from = len.saturating_sub(TAIL);
        let mut buf = Vec::new();
        if f.seek(SeekFrom::Start(from)).is_ok() && f.read_to_end(&mut buf).is_ok() {
            text = String::from_utf8_lossy(&buf).into_owned();
            if from > 0 {
                // La primera línea, a medias.
                text = text
                    .split_once('\n')
                    .map(|(_, r)| r.to_owned())
                    .unwrap_or_default();
            }
        }
    }
    (
        activity(&text, since),
        crate::transcript::stopped_by_limit(path),
    )
}

/// Tras acabar un turno después de pararse, ¿se olvida la espera? Si el usuario le escribió
/// directamente, o si hizo trabajo propio con cupo (lo empezó su propio trabajo, no acabó en el
/// aviso de límite y la cuenta tiene cupo). Un mensaje de otra sesión, un aviso de nido o
/// contestar una pregunta, no.
pub fn forgets(a: Activity, limited: bool, room: Option<bool>) -> bool {
    a.human || (a.last == Some(Origin::Own) && !limited && room == Some(true))
}

/// Las esperas de las sesiones de este equipo.
pub struct QuotaWaits {
    path: PathBuf,
    waits: Mutex<Vec<Wait>>,
}

impl QuotaWaits {
    /// Las de `path`; si el fichero no se entiende, se aparta (`.json.bad`) y se empieza de cero.
    pub fn load(path: &Path) -> Self {
        let waits = match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                eprintln!("nido: {} no se entiende ({e}): se aparta", path.display());
                let _ = std::fs::rename(path, path.with_extension("json.bad"));
                Vec::new()
            }),
            Err(_) => Vec::new(),
        };
        Self {
            path: path.to_owned(),
            waits: Mutex::new(waits),
        }
    }

    fn save(&self, waits: &[Wait]) {
        let res = serde_json::to_vec_pretty(waits)
            .map_err(std::io::Error::other)
            .and_then(|b| crate::sys::write_private_atomic(&self.path, &b));
        if let Err(e) = res {
            eprintln!("nido: no se pudo guardar {}: {e}", self.path.display());
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Vec<Wait>) -> (T, bool)) -> T {
        let mut waits = self.waits.lock().expect("esperas");
        let (out, changed) = f(&mut waits);
        if changed {
            self.save(&waits);
        }
        out
    }

    /// Apunta una espera; la que hubiera de esa sesión, fuera.
    pub fn put(&self, w: Wait) {
        self.with(|v| {
            v.retain(|x| x.session != w.session);
            v.push(w);
            ((), true)
        })
    }

    pub fn get(&self, session: &str) -> Option<Wait> {
        self.waits
            .lock()
            .expect("esperas")
            .iter()
            .find(|w| w.session == session)
            .cloned()
    }

    pub fn all(&self) -> Vec<Wait> {
        self.waits.lock().expect("esperas").clone()
    }

    /// La quita y la devuelve (para despertarla: si no se puede, [`Self::restore`]).
    pub fn take(&self, session: &str) -> Option<Wait> {
        self.with(|v| {
            let i = v.iter().position(|w| w.session == session);
            let w = i.map(|i| v.remove(i));
            let changed = w.is_some();
            (w, changed)
        })
    }

    /// La vuelve a poner, salvo que la sesión ya haya apuntado otra entre medias.
    pub fn restore(&self, w: Wait) {
        self.with(|v| {
            if v.iter().any(|x| x.session == w.session) {
                return ((), false);
            }
            v.push(w);
            ((), true)
        })
    }

    /// Fuera la de esa sesión (se borró, o ya se retomó). Dice si había.
    pub fn forget(&self, session: &str) -> bool {
        self.take(session).is_some()
    }

    /// Cambia la de esa sesión (si la hay), y la guarda si ha cambiado. Devuelve lo que diga `f`.
    pub fn update<T>(&self, session: &str, f: impl FnOnce(&mut Wait) -> T) -> Option<T> {
        self.with(|v| {
            let Some(w) = v.iter_mut().find(|w| w.session == session) else {
                return (None, false);
            };
            let before = w.clone();
            let out = f(w);
            let changed = *w != before;
            (Some(out), changed)
        })
    }
}

/// El evento de los mensajes con los que nido la despierta.
pub const EVENT: &str = "quota_available";
/// Lo que se escribe en su caja si no tiene channel (lo mismo que tras un cambio de cuenta).
pub const CONTINUE: &str = "continúa";
/// Cada cuánto se mira, si hay alguna esperando.
const TICK: Duration = Duration::from_secs(5);

/// Cómo se la despierta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Un mensaje de nido en su bandeja: con channel, le llega ya; parada, al arrancar.
    Inbox,
    /// «continúa» escrito en su caja: viva y sin channel.
    Type,
    /// Ahora no (arrancando, sin su Claude, o con la conversación en segundo plano): en la
    /// vuelta siguiente.
    Later,
}

/// Como `send` (ver `mcp_api::decide`): parada o con channel, a la bandeja; viva sin channel, se
/// escribe, pero no recién arrancada (aún puede tener channel) salvo que su pantalla ya haya
/// dicho que no lo tendrá, ni sin su Claude, ni con la conversación en segundo plano.
pub fn route(
    alive: bool,
    running: bool,
    channel: bool,
    started: Duration,
    refused: Option<Refusal>,
) -> Route {
    if !alive || channel {
        return Route::Inbox;
    }
    match refused {
        Some(Refusal::NoClaude | Refusal::Parked) => Route::Later,
        _ if !running => Route::Later,
        None if started < crate::mcp_api::STARTUP => Route::Later,
        _ => Route::Type,
    }
}

/// Lo que le dice nido (en inglés, lo lee el modelo): la respuesta a su propio `wait_quota`, con
/// la nota que dejó.
pub fn wake_text(q: &Quota, note: Option<&str>) -> String {
    let account = match &q.alias {
        Some(a) => format!("account \"{a}\""),
        None => format!("account {}", q.number),
    };
    let mut t = format!(
        "[nido] Usage is available again ({account}): continue with what you were doing. This \
         answers your own earlier wait_quota call."
    );
    if let Some(n) = note {
        t.push_str(&format!(" Your note from then: {n}"));
    }
    t
}

/// El mensaje de nido que la despierta: como los avisos de las suscripciones, con la sesión
/// escrita entera (`address`, `equipo/id`) y el equipo.
pub fn wake_msg(
    address: &str,
    machine: &str,
    name: &str,
    q: &Quota,
    note: Option<&str>,
    at: u64,
) -> Msg {
    Msg {
        id: crate::server::uuid_v4(),
        from: "nido".into(),
        from_id: "nido".into(),
        machine: machine.to_owned(),
        text: wake_text(q, note),
        at,
        notice: Some(Notice {
            event: EVENT.into(),
            session: address.to_owned(),
            session_name: name.to_owned(),
            time: crate::subscriptions::time(at),
        }),
    }
}

/// Lo que pasó al escribirle «continúa».
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    Done,
    /// Ya trabaja (la retomó el usuario): no hace falta.
    Working,
    /// Hay algo escrito en su caja, un menú, o no se ve la caja: en la vuelta siguiente.
    NotNow,
}

/// Le escribe «continúa» solo con la caja vacía, sin menú y Claude sin trabajar. Como al
/// retomarla nido tras una parada por otra cuenta (`prompt::resume_after_other_account`): si
/// Claude pregunta de qué cuenta es la conversación (ya estaba, o sale al mandarlo), sigue con la
/// activa y, si Claude no lo manda él solo, lo vuelve a escribir, una vez y nunca encima de un
/// borrador.
pub async fn type_continue<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    scr: &mut crate::prompt::Screen<R, W>,
) -> Result<Typed, String> {
    let t = scr.screen().await?;
    if crate::prompt::working(&t) {
        return Ok(Typed::Working);
    }
    // La pregunta de la cuenta tapa la caja: esa la contesta lo de abajo. Si no se reconocen sus
    // opciones no se toca (la contesta el usuario): en la vuelta siguiente, sin dar error.
    let account = crate::prompt::other_account(&t);
    if matches!(account, Some(crate::prompt::OtherAccount::Unknown)) {
        return Ok(Typed::NotNow);
    }
    if account.is_none()
        && (crate::prompt::parse(&t).is_some()
            || crate::prompt::input_box(&t).is_none_or(|b| !b.is_empty()))
    {
        return Ok(Typed::NotNow);
    }
    let r = crate::prompt::resume_after_other_account(scr).await?;
    Ok(if r.resumed {
        Typed::Done
    } else {
        Typed::NotNow
    })
}

/// Mira las esperas cada [`TICK`] (si hay alguna), con la cuenta activa de ahora.
pub fn spawn(st: Arc<AppState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if st.quota_waits.all().is_empty() {
                continue;
            }
            let q = st.accounts.quota().await;
            let (snaps, ids) = crate::subscriptions::snaps(&st).await;
            step(&st, &snaps, &ids, q.as_ref()).await;
        }
    });
}

/// Una vuelta: fuera las de sesiones borradas o que el usuario ha retomado (ver [`forgets`]);
/// despierta las que toca (ya paradas tras apuntarla y sin trabajar). `ids`: las sesiones del
/// registro.
pub async fn step(st: &AppState, snaps: &[Snap], ids: &HashSet<String>, q: Option<&Quota>) {
    for w in st.quota_waits.all() {
        if !ids.contains(&w.session) {
            st.quota_waits.forget(&w.session);
            continue;
        }
        let Some(s) = snaps.iter().find(|s| s.id == w.session) else {
            continue;
        };
        let busy = s.alive && s.running && s.status.as_deref() == Some("busy");
        let ended = st
            .quota_waits
            .update(&w.session, |w| w.turn_ended(busy, s.finished))
            .unwrap_or(false);
        if ended {
            let (a, limited) = match crate::subscriptions::transcript_cached(st, &s.id).await {
                Some(p) => {
                    let since = w.since;
                    tokio::task::spawn_blocking(move || read_activity(&p, since))
                        .await
                        .unwrap_or_default()
                }
                None => Default::default(),
            };
            if forgets(a, limited, q.and_then(|q| q.room)) {
                st.quota_waits.forget(&w.session);
                continue;
            }
            st.quota_waits
                .update(&w.session, |w| w.turn_seen(s.finished));
        }
        let now = crate::oauth::now_ms();
        let due = st.quota_waits.update(&w.session, |w| {
            let handed_off = w.handed.is_some_and(|h| now < h + HANDOFF_MS);
            let due = w.check(q) && w.stopped() && !busy && !handed_off;
            // Por un cambio de cuenta: de eso se encarga también `resume_limited`.
            (
                due,
                w.account.is_some_and(|a| q.is_some_and(|q| q.number != a)),
            )
        });
        if let (Some((true, switched)), Some(q)) = (due, q) {
            wake(st, s, q, switched).await;
        }
    }
}

/// La despierta, de uno en uno con lo demás que se le escribe (`resume_limited`). Si ya no está
/// (la retomó `resume_limited`), nada; si no se puede ahora, la espera vuelve. Tras un cambio de
/// cuenta (`switched`), una parada por el límite (según su transcripción) es de
/// `resume_limited`, que la retoma con la cuenta nueva y entonces olvida la espera: se le deja
/// (`handed`) sin escribirle nada, así no le llegan dos «continúa». Si no la retoma en
/// [`HANDOFF_MS`] (la cuenta cambió fuera de nido, o no pudo), se la despierta.
async fn wake(st: &AppState, s: &Snap, q: &Quota, switched: bool) {
    let _one = st.turn(&s.id).await;
    let Some(w) = st.quota_waits.take(&s.id) else {
        return;
    };
    if switched
        && w.handed.is_none()
        && let Some(p) = crate::subscriptions::transcript_cached(st, &s.id).await
    {
        let limited = tokio::task::spawn_blocking(move || crate::transcript::stopped_by_limit(&p))
            .await
            .unwrap_or(false);
        if limited {
            eprintln!(
                "nido: {} se paró por el límite: la retoma el cambio de cuenta (wait_quota)",
                s.name
            );
            st.quota_waits.restore(Wait {
                handed: Some(crate::oauth::now_ms()),
                ..w
            });
            return;
        }
    }
    let holder = crate::launch::holder_started(&st.paths, &s.id)
        .map(|t| SystemTime::now().duration_since(t).unwrap_or_default());
    let started = crate::mcp_api::started(holder, st.inbox.uptime());
    let how = route(
        s.alive,
        s.running,
        st.inbox.channel(&s.id),
        started,
        st.inbox.refusal(&s.id),
    );
    let done = match how {
        Route::Inbox => {
            let me = crate::mcp_api::Machine::of(st);
            let msg = wake_msg(
                &me.shown(&s.id),
                &me.name,
                &s.name,
                q,
                w.note.as_deref(),
                crate::oauth::now_ms(),
            );
            let pushed = st.inbox.push(&s.id, msg).is_ok();
            if pushed {
                // Su `pending` en la lista, ya (como al encolar con `send`).
                st.refresh.notify_one();
            }
            pushed
        }
        Route::Later => false,
        Route::Type => match type_here(st, &s.id).await {
            Ok(Typed::Done | Typed::Working) => true,
            Ok(Typed::NotNow) => false,
            Err(e) => {
                eprintln!("nido: no se pudo despertar a {} (wait_quota): {e}", s.name);
                false
            }
        },
    };
    if done {
        eprintln!("nido: {} despierta: ya hay uso (wait_quota)", s.name);
    } else {
        st.quota_waits.restore(w);
    }
}

async fn type_here(st: &AppState, id: &str) -> Result<Typed, String> {
    let hello = crate::proto::Hello {
        role: crate::proto::Role::Viewer,
        cols: 80,
        rows: 24,
    };
    let stream = crate::server::holder_connect(st, id, hello)
        .await
        .map_err(|e| e.to_string())?;
    let (rd, wr) = crate::ipc::split(stream);
    let mut scr = crate::prompt::Screen::new(rd, wr);
    type_continue(&mut scr).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    #[serde(default)]
    note: Option<String>,
}

/// La herramienta `wait_quota`: la sesión que llama espera a que haya cupo. Solo la propia (de
/// este equipo), y solo si usa la cuenta de Claude por defecto (la que nido mide y cambia).
pub async fn tool(
    st: &AppState,
    caller: &crate::mcp_api::Caller,
    args: Value,
) -> Result<Value, crate::mcp_api::Fail> {
    use crate::mcp_api::{args_of, fail};
    let a: WaitArgs = args_of(args)?;
    if !caller.local {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "wait_quota solo vale para la sesión que la llama",
        ));
    }
    let s = crate::mcp_api::session_here(st, &caller.id).await?;
    if crate::accounts::disabled() {
        return Err(fail(StatusCode::CONFLICT, NOT_HERE_OFF));
    }
    // Las de utebo/ia no son de ninguna cuenta de Claude (ver `server::claude_account`).
    if crate::server::claude_account(&s, &st.paths.home).is_none() {
        return Err(fail(StatusCode::CONFLICT, NOT_HERE_OTHER));
    }
    let q = st.accounts.quota().await;
    let w = Wait::new(&s.id, a.note.as_deref(), crate::oauth::now_ms(), q.as_ref());
    st.quota_waits.put(w);
    Ok(json!({ "status": "waiting", "note": crate::i18n::tr(WAITING) }))
}

const WAITING: &str = "apuntada: nido te despertará una vez, con un mensaje suyo (o escribiendo \
                       «continúa»), cuando la cuenta de Claude de este equipo vuelva a tener uso; \
                       ya puedes pararte";
const NOT_HERE_OFF: &str = "no aplica: las cuentas de Claude están desactivadas en este nido \
                            (NIDO_ACCOUNTS=off)";
const NOT_HERE_OTHER: &str = "no aplica: esta sesión no usa la cuenta de Claude por defecto de \
                              este equipo, que es la que nido mide y cambia";

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_800_000_000_000; // ms

    /// La cuenta `number` medida a `measured_s` (s), con lo más gastado y su reinicio (s).
    fn q(
        number: u32,
        room: Option<bool>,
        measured_s: u64,
        used: Option<f64>,
        resets_s: u64,
    ) -> Quota {
        Quota {
            number,
            alias: None,
            room,
            measured_at: Some(measured_s),
            used,
            resets_at: used.map(|_| resets_s as f64),
        }
    }

    #[test]
    fn a_wait_starts_with_the_account_its_usage_and_a_trimmed_note() {
        let now_s = T0 / 1000;
        let full = q(1, Some(false), now_s, Some(100.0), now_s + 600);
        let w = Wait::new("s1", Some("  sigue con el paso 3 \n"), T0, Some(&full));
        assert_eq!(w.note.as_deref(), Some("sigue con el paso 3"));
        assert_eq!(w.account, Some(1));
        assert_eq!(
            (w.used, w.resets_at),
            (Some(100.0), Some((now_s + 600) as f64))
        );
        let long = "x".repeat(NOTE_MAX + 50);
        let w = Wait::new("s1", Some(&long), T0, None);
        assert_eq!(w.note.unwrap().chars().count(), NOTE_MAX);
        let w = Wait::new("s1", Some("   "), T0, Some(&q(2, None, 0, None, 0)));
        assert_eq!((w.note, w.account, w.used), (None, Some(2), None));
    }

    #[test]
    fn stopping_at_95_percent_does_not_wake_it_with_the_same_usage() {
        let now_s = T0 / 1000;
        let reset = now_s + 3600;
        let q1 = |room, at, used| q(1, Some(room), at, Some(used), reset);
        let mut w = Wait::new("s", None, T0, Some(&q1(true, now_s - 10, 95.0)));
        // Con cupo según el cambio automático, pero con el mismo uso: ni a los 10 min ni después.
        for at in [now_s + 600, now_s + 1200, now_s + 3000] {
            assert!(!w.check(Some(&q1(true, at, 95.0))), "{at}");
        }
        assert!(!w.check(Some(&q1(true, now_s + 3100, 96.0))));
        assert!(
            !w.check(Some(&q1(true, now_s + 3200, 85.5))),
            "9,5 puntos menos: aún no"
        );
        // Diez puntos menos (se reinició otra ventana más gastada que no se veía, un ajuste...).
        assert!(w.clone().check(Some(&q1(true, now_s + 3300, 85.0))));
        // Una medida de después del reinicio de esa ventana.
        assert!(!w.check(Some(&q(1, Some(true), reset - 1, Some(95.0), reset))));
        assert!(w.check(Some(&q(
            1,
            Some(true),
            reset + 30,
            Some(2.0),
            reset + 18000
        ))));
    }

    #[test]
    fn it_wakes_when_the_window_resets_or_the_account_changes() {
        let now_s = T0 / 1000;
        let reset = now_s + 600;
        // Al límite al apuntarla: con una medida de después del reinicio, con cupo.
        let mut w = Wait::new(
            "s",
            None,
            T0,
            Some(&q(1, Some(false), now_s, Some(100.0), reset)),
        );
        assert!(!w.check(Some(&q(1, Some(false), now_s + 30, Some(100.0), reset))));
        assert!(
            !w.check(Some(&q(1, None, reset + 30, None, 0))),
            "sin saberlo, nada"
        );
        assert!(!w.check(None));
        assert!(w.check(Some(&q(
            1,
            Some(true),
            reset + 60,
            Some(30.0),
            reset + 18000
        ))));
        // Al límite de la semanal aunque la de 5 h se reinicie: sin cupo, nada.
        let mut w = Wait::new(
            "s",
            None,
            T0,
            Some(&q(1, Some(false), now_s, Some(100.0), reset)),
        );
        assert!(!w.check(Some(&q(
            1,
            Some(false),
            reset + 60,
            Some(100.0),
            reset + 86400
        ))));
        // Otra cuenta con cupo (cambio automático o a mano): enseguida; sin cupo o sin medir, no.
        let mut w = Wait::new(
            "s",
            None,
            T0,
            Some(&q(1, Some(false), now_s, Some(100.0), reset)),
        );
        assert!(!w.check(Some(&q(2, Some(false), now_s + 30, Some(99.5), reset))));
        assert!(
            !w.check(Some(&q(2, None, now_s + 30, None, 0))),
            "sin medir aún"
        );
        assert!(w.check(Some(&q(2, Some(true), now_s + 40, Some(95.0), reset))));
        // Sin saber la cuenta al apuntarla: la primera que se sepa (y su uso) es la de entonces.
        let mut w = Wait::new("s", None, T0, None);
        assert!(!w.check(Some(&q(3, Some(true), now_s + 30, Some(95.0), reset))));
        assert_eq!((w.account, w.used), (Some(3), Some(95.0)));
        assert!(!w.check(Some(&q(3, Some(true), now_s + 60, Some(95.0), reset))));
        assert!(
            w.clone()
                .check(Some(&q(3, Some(true), reset + 1, Some(5.0), reset + 18000))),
            "tras el reinicio de su ventana"
        );
        assert!(w.check(Some(&q(4, Some(true), now_s + 40, Some(95.0), reset))));
        // Con la cuenta pero sin medida reciente al apuntarla: la primera medida es la base.
        let mut w = Wait::new("s", None, T0, Some(&q(1, None, now_s, None, 0)));
        assert!(!w.check(Some(&q(1, Some(true), now_s + 60, Some(95.0), reset))));
        assert!(!w.check(Some(&q(1, Some(true), now_s + 120, Some(95.0), reset))));
        assert!(w.check(Some(&q(1, Some(true), now_s + 180, Some(80.0), reset))));
    }

    #[test]
    fn the_turn_that_called_it_does_not_count() {
        let mut w = Wait::new("s", None, T0, None);
        assert!(!w.stopped());
        // Aún en el turno en el que la llamó.
        assert!(!w.turn_ended(true, 5));
        assert!(!w.turn_ended(true, 5));
        // Se para: línea base.
        assert!(!w.turn_ended(false, 7));
        assert!(w.stopped());
        assert_eq!(w.idle_at, Some(7));
        assert!(!w.turn_ended(false, 7));
        // Trabajando no se mira nada; al acabar otro turno (aunque sea corto), sí, una vez.
        assert!(!w.turn_ended(true, 7));
        assert!(w.turn_ended(false, 9));
        w.turn_seen(9);
        assert!(!w.turn_ended(false, 9));
    }

    /// Una línea de la transcripción, de las `HH:MM` del 15/01/2027.
    fn line(at: &str, mut v: serde_json::Value) -> String {
        v["timestamp"] = format!("2027-01-15T{at}:00.000Z").into();
        v.to_string()
    }

    #[test]
    fn what_started_each_turn() {
        // Las 08:00 del 15/01/2027, en ms.
        let since = 1_800_000_000_000;
        let user = |at, extra: serde_json::Value| {
            let mut v = serde_json::json!({"type": "user", "message": {"content": "hola"}});
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            line(at, v)
        };
        let typed = user(
            "08:10",
            serde_json::json!({"promptSource": "typed", "origin": {"kind": "human"}}),
        );
        let channel = user(
            "08:10",
            serde_json::json!({"isMeta": true, "origin": {"kind": "channel"},
                "message": {"content": "<channel source=\"nido\" from=\"nido\">x</channel>"}}),
        );
        let peer = user(
            "08:10",
            serde_json::json!({"isMeta": true, "origin": {"kind": "peer"}}),
        );
        let task = user(
            "08:10",
            serde_json::json!({"origin": {"kind": "task-notification"},
                "message": {"content": "<task-notification>…"}}),
        );
        let answer = user(
            "08:10",
            serde_json::json!({"message": {"content": [{"type": "tool_result", "tool_use_id": "t",
                "content": "Sí"}]}}),
        );
        let queued_human = line(
            "08:10",
            serde_json::json!({"type": "attachment", "attachment": {"type": "queued_command",
                "prompt": "y esto", "commandMode": "prompt", "origin": {"kind": "human"}}}),
        );
        let queued_channel = line(
            "08:10",
            serde_json::json!({"type": "attachment", "attachment": {"type": "queued_command",
                "prompt": "<channel source=\"nido\">x</channel>", "commandMode": "prompt"}}),
        );
        let old_plain = user("08:10", serde_json::json!({}));
        let compact = user(
            "08:10",
            serde_json::json!({"isCompactSummary": true, "isVisibleInTranscriptOnly": true,
                "message": {"content": "This session is being continued from a previous \
                conversation that ran out of context."}}),
        );
        let before = user("07:50", serde_json::json!({"origin": {"kind": "human"}}));
        let side = user(
            "08:10",
            serde_json::json!({"isSidechain": true, "origin": {"kind": "human"}}),
        );
        let a = |lines: &[&String]| {
            activity(
                &lines
                    .iter()
                    .map(|l| l.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                since,
            )
        };
        let human = Activity {
            human: true,
            last: Some(Origin::Human),
        };
        assert_eq!(a(&[&typed]), human);
        assert_eq!(a(&[&queued_human]), human);
        assert_eq!(a(&[&old_plain]), human, "sin origen (Claude Code de antes)");
        assert_eq!(
            a(&[&compact]),
            Activity::default(),
            "el resumen de una compactación"
        );
        assert_eq!(
            a(&[&channel]),
            Activity {
                human: false,
                last: Some(Origin::Message)
            }
        );
        assert_eq!(a(&[&peer]).last, Some(Origin::Message));
        assert_eq!(a(&[&queued_channel]).last, Some(Origin::Message));
        assert_eq!(
            a(&[&task]),
            Activity {
                human: false,
                last: Some(Origin::Own)
            }
        );
        assert_eq!(
            a(&[&answer]),
            Activity::default(),
            "contestar no empieza un turno"
        );
        assert_eq!(
            a(&[&before, &side]),
            Activity::default(),
            "antes de apuntarla, o de un subagente"
        );
        assert_eq!(
            a(&[&typed, &channel]),
            Activity {
                human: true,
                last: Some(Origin::Message)
            }
        );
        assert_eq!(a(&[&"{roto".to_owned()]), Activity::default());
    }

    #[test]
    fn only_the_user_or_its_own_work_with_quota_forget_it() {
        let human = Activity {
            human: true,
            last: Some(Origin::Message),
        };
        let msg = Activity {
            human: false,
            last: Some(Origin::Message),
        };
        let own = Activity {
            human: false,
            last: Some(Origin::Own),
        };
        let none = Activity::default();
        // El usuario le escribió: siempre.
        assert!(forgets(human, true, Some(false)));
        // Un send, un aviso de nido, contestar una pregunta: nunca.
        for limited in [false, true] {
            for room in [None, Some(false), Some(true)] {
                assert!(!forgets(msg, limited, room));
                assert!(!forgets(none, limited, room));
            }
        }
        // Su propio trabajo, solo si acabó bien y con cupo.
        assert!(forgets(own, false, Some(true)));
        assert!(
            !forgets(own, true, Some(true)),
            "acabó en el aviso de límite"
        );
        assert!(!forgets(own, false, Some(false)));
        assert!(!forgets(own, false, None));
    }

    #[test]
    fn waits_survive_a_restart_one_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quota_waits.json");
        let st = QuotaWaits::load(&path);
        st.put(Wait::new("a", Some("uno"), T0, None));
        st.put(Wait::new("b", None, T0, None));
        st.put(Wait::new("a", Some("dos"), T0 + 1, None));
        assert_eq!(st.all().len(), 2);
        assert_eq!(st.update("b", |w| w.idle_at = Some(3)), Some(()));
        assert_eq!(st.update("zz", |w| w.idle_at = Some(3)), None);
        let again = QuotaWaits::load(&path);
        assert_eq!(again.get("a").unwrap().note.as_deref(), Some("dos"));
        assert_eq!(again.get("b").unwrap().idle_at, Some(3));
        // Tomada para despertarla: si no se puede, vuelve, salvo que haya otra nueva.
        let a = again.take("a").unwrap();
        assert_eq!(again.get("a"), None);
        again.restore(a.clone());
        assert_eq!(again.get("a"), Some(a.clone()));
        again.take("a");
        again.put(Wait::new("a", Some("tres"), T0 + 2, None));
        again.restore(a);
        assert_eq!(again.get("a").unwrap().note.as_deref(), Some("tres"));
        assert!(again.forget("b"));
        assert!(!again.forget("b"));
        assert_eq!(QuotaWaits::load(&path).all().len(), 1);
        // Un fichero roto se aparta.
        std::fs::write(&path, b"{roto").unwrap();
        assert!(QuotaWaits::load(&path).all().is_empty());
        assert!(path.with_extension("json.bad").exists());
    }

    #[test]
    fn how_to_wake_it_like_send() {
        let old = Duration::from_secs(600);
        let young = Duration::from_secs(5);
        assert_eq!(
            route(false, false, false, old, None),
            Route::Inbox,
            "parada"
        );
        assert_eq!(
            route(true, true, true, young, None),
            Route::Inbox,
            "con channel"
        );
        assert_eq!(route(true, true, false, old, None), Route::Type);
        assert_eq!(
            route(true, true, false, young, None),
            Route::Later,
            "arrancando"
        );
        assert_eq!(
            route(true, true, false, young, Some(Refusal::NoServer)),
            Route::Type,
            "ya se sabe que no tendrá channel"
        );
        assert_eq!(
            route(true, false, false, old, None),
            Route::Later,
            "sin Claude"
        );
        for r in [Refusal::NoClaude, Refusal::Parked] {
            assert_eq!(route(true, true, false, old, Some(r)), Route::Later);
        }
    }

    #[test]
    fn the_wake_message_answers_its_own_call() {
        let mut q2 = q(2, Some(true), 0, None, 0);
        let m = wake_msg("Prueba/s1", "Prueba", "obra", &q2, Some("paso 3"), T0);
        assert_eq!(m.machine, "Prueba");
        assert_eq!((m.from.as_str(), m.from_id.as_str()), ("nido", "nido"));
        assert_eq!(
            m.text,
            "[nido] Usage is available again (account 2): continue with what you were doing. \
             This answers your own earlier wait_quota call. Your note from then: paso 3"
        );
        q2.alias = Some("trabajo".into());
        assert!(
            wake_text(&q2, None)
                .starts_with("[nido] Usage is available again (account \"trabajo\"):")
        );
        let n = m.notice.unwrap();
        assert_eq!((n.event.as_str(), n.session.as_str()), (EVENT, "Prueba/s1"));
        assert_eq!(n.session_name, "obra");
        assert_eq!(n.time, crate::subscriptions::time(T0));
        assert!(!wake_text(&q2, None).contains("note"));
        assert!(!m.text.contains('@'), "nunca el correo");
    }

    fn fake(
        f: impl FnOnce(&mut crate::prompt::fake::Claude),
    ) -> Arc<std::sync::Mutex<crate::prompt::fake::Claude>> {
        let mut c = crate::prompt::fake::Claude::default();
        f(&mut c);
        Arc::new(std::sync::Mutex::new(c))
    }

    #[tokio::test(start_paused = true)]
    async fn continue_is_typed_only_into_an_empty_box_of_an_idle_claude() {
        let c = fake(|_| {});
        let mut scr = crate::prompt::fake::screen_of(&c);
        assert_eq!(type_continue(&mut scr).await, Ok(Typed::Done));
        let keys = c.lock().unwrap().keys.clone();
        assert_eq!(
            keys.first(),
            Some(&"\x1b[200~continúa\x1b[201~".as_bytes().to_vec())
        );
        assert!(keys.iter().any(|k| k == b"\r"), "{keys:?}");
        for (what, c) in [
            ("trabajando", fake(|c| c.working = true)),
            ("con algo escrito", fake(|c| c.input = "a medias".into())),
            ("con un permiso", fake(|c| c.permission = true)),
        ] {
            let mut scr = crate::prompt::fake::screen_of(&c);
            let want = if what == "trabajando" {
                Typed::Working
            } else {
                Typed::NotNow
            };
            assert_eq!(type_continue(&mut scr).await, Ok(want), "{what}");
            assert!(c.lock().unwrap().keys.is_empty(), "{what}: nada escrito");
        }
    }

    /// Si Claude pregunta de qué cuenta es la conversación (ya en pantalla, o al mandarlo), se
    /// sigue con la activa y «continúa» llega una sola vez, aunque Claude lo mande él solo.
    #[tokio::test(start_paused = true)]
    async fn continue_gets_past_the_other_account_question() {
        let on_screen = |c: &mut crate::prompt::fake::Claude| c.account_ask = Some((false, 0));
        let on_send = |c: &mut crate::prompt::fake::Claude| c.ask_account_on_send = true;
        let resends = |c: &mut crate::prompt::fake::Claude| {
            c.ask_account_on_send = true;
            c.account_resends = Some(1);
        };
        for (what, c) in [
            ("ya en pantalla", fake(on_screen)),
            ("al mandarlo", fake(on_send)),
            ("al mandarlo, y lo manda él", fake(resends)),
        ] {
            let mut scr = crate::prompt::fake::screen_of(&c);
            assert_eq!(type_continue(&mut scr).await, Ok(Typed::Done), "{what}");
            // Unas lecturas más: así ya le ha llegado todo lo escrito (y lo que manda él).
            for _ in 0..30 {
                scr.screen().await.unwrap();
            }
            let c = c.lock().unwrap();
            assert_eq!(c.account_picked, ["don't ask again", "continue"], "{what}");
            assert_eq!(
                c.log.iter().filter(|l| *l == "❯ continúa").count(),
                1,
                "{what}: {:?}",
                c.log
            );
            assert!(!c.keys.iter().any(|k| k == b"\x1b"), "{what}: sin Esc");
        }
    }
}
