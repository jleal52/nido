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

/// Si al apuntarla ya había cupo (la sesión se equivocó), se espera a que una medida de al menos
/// esto después lo confirme (ms).
pub const RECHECK_MS: u64 = 10 * 60 * 1000;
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
    /// Esa cuenta ha estado sin cupo desde que se apuntó.
    #[serde(default)]
    pub full: bool,
    /// El fin de turno (`finished` del registro) de cuando se la vio parada por primera vez tras
    /// apuntarla: el turno en el que llamó a `wait_quota` acaba después, y no cuenta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_at: Option<u64>,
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
            full: q.is_some_and(|q| q.room == Some(false)),
            idle_at: None,
        }
    }

    /// Apunta lo que se sabe ahora de la cuenta activa (`q`) y dice si toca despertarla: con
    /// cupo, y la cuenta es otra que al apuntarla, o ha estado sin cupo desde entonces, o una
    /// medida de al menos [`RECHECK_MS`] después de apuntarla lo confirma. Sin saber la cuenta
    /// al apuntarla, la primera que se sepa hace de la de entonces.
    pub fn check(&mut self, q: Option<&Quota>) -> bool {
        let Some(q) = q else { return false };
        let account = *self.account.get_or_insert(q.number);
        match q.room {
            Some(false) => {
                if account == q.number {
                    self.full = true;
                }
                false
            }
            None => false,
            Some(true) => {
                account != q.number
                    || self.full
                    || q.measured_at
                        .is_some_and(|t| t.saturating_mul(1000) >= self.since + RECHECK_MS)
            }
        }
    }

    /// ¿Ha vuelto a trabajar sola (la retomó el usuario) desde que se paró tras apuntarla?
    /// `busy`: su Claude trabaja ahora; `finished`: su último fin de turno según el registro. La
    /// primera vez que se la ve sin trabajar es la línea base; luego, trabajar o un fin de turno
    /// más (uno corto entre dos vueltas) es que volvió.
    pub fn resumed_alone(&mut self, busy: bool, finished: u64) -> bool {
        match self.idle_at {
            None => {
                if !busy {
                    self.idle_at = Some(finished);
                }
                false
            }
            Some(base) => busy || finished > base,
        }
    }

    /// Ya se ha parado tras apuntarla: se la puede despertar.
    pub fn stopped(&self) -> bool {
        self.idle_at.is_some()
    }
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
    let mut t = format!(
        "[nido] Usage is available again (account {}, {}): continue with what you were doing. \
         This answers your own earlier wait_quota call.",
        q.number, q.name
    );
    if let Some(n) = note {
        t.push_str(&format!(" Your note from then: {n}"));
    }
    t
}

/// El mensaje de nido que la despierta.
pub fn wake_msg(id: &str, name: &str, q: &Quota, note: Option<&str>, at: u64) -> Msg {
    Msg {
        id: crate::server::uuid_v4(),
        from: "nido".into(),
        from_id: "nido".into(),
        machine: String::new(),
        text: wake_text(q, note),
        at,
        notice: Some(Notice {
            event: EVENT.into(),
            session: id.to_owned(),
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

/// Le escribe «continúa» solo con la caja vacía, sin menú y Claude sin trabajar.
pub async fn type_continue<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    scr: &mut crate::prompt::Screen<R, W>,
) -> Result<Typed, String> {
    let t = scr.screen().await?;
    if crate::prompt::working(&t) {
        return Ok(Typed::Working);
    }
    if crate::prompt::parse(&t).is_some()
        || crate::prompt::input_box(&t).is_none_or(|b| !b.is_empty())
    {
        return Ok(Typed::NotNow);
    }
    crate::prompt::send_message(scr, CONTINUE).await?;
    Ok(Typed::Done)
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

/// Una vuelta: fuera las de sesiones borradas o que han vuelto a trabajar solas; despierta las
/// que toca (ya paradas tras apuntarla y sin trabajar). `ids`: las sesiones del registro.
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
        let due = st.quota_waits.update(&w.session, |w| {
            if w.resumed_alone(busy, s.finished) {
                return None;
            }
            Some(w.check(q) && w.stopped() && !busy)
        });
        match (due, q) {
            (Some(None), _) => {
                st.quota_waits.forget(&w.session);
            }
            (Some(Some(true)), Some(q)) => wake(st, s, q).await,
            _ => {}
        }
    }
}

/// La despierta, de uno en uno con lo demás que se le escribe (`resume_limited`). Si ya no está
/// (la retomó `resume_limited`), nada; si no se puede ahora, la espera vuelve.
async fn wake(st: &AppState, s: &Snap, q: &Quota) {
    let _one = st.turn(&s.id).await;
    let Some(w) = st.quota_waits.take(&s.id) else {
        return;
    };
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
            let msg = wake_msg(&s.id, &s.name, q, w.note.as_deref(), crate::oauth::now_ms());
            st.inbox.push(&s.id, msg).is_ok()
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
        if how != Route::Later {
            eprintln!("nido: {} despierta: ya hay uso (wait_quota)", s.name);
        }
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
    let default = s
        .claude
        .as_ref()
        .is_some_and(|l| crate::server::default_account(l, &st.paths.home));
    if !default {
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

    fn q(number: u32, room: Option<bool>, measured_s: u64) -> Quota {
        Quota {
            number,
            name: format!("c{number}@example.com"),
            room,
            measured_at: Some(measured_s),
        }
    }

    #[test]
    fn a_wait_starts_with_the_account_and_a_trimmed_note() {
        let full = q(1, Some(false), T0 / 1000);
        let w = Wait::new("s1", Some("  sigue con el paso 3 \n"), T0, Some(&full));
        assert_eq!(w.note.as_deref(), Some("sigue con el paso 3"));
        assert_eq!(w.account, Some(1));
        assert!(w.full);
        let long = "x".repeat(NOTE_MAX + 50);
        let w = Wait::new("s1", Some(&long), T0, None);
        assert_eq!(w.note.unwrap().chars().count(), NOTE_MAX);
        let w = Wait::new("s1", Some("   "), T0, Some(&q(2, Some(true), 0)));
        assert_eq!((w.note, w.account, w.full), (None, Some(2), false));
    }

    #[test]
    fn it_wakes_when_the_window_resets_or_the_account_changes() {
        let now_s = T0 / 1000;
        // Al límite al apuntarla: con cupo de nuevo (la ventana se reinició), enseguida.
        let mut w = Wait::new("s", None, T0, Some(&q(1, Some(false), now_s)));
        assert!(!w.check(Some(&q(1, Some(false), now_s + 30))));
        assert!(!w.check(Some(&q(1, None, now_s + 30))), "sin saberlo, nada");
        assert!(!w.check(None));
        assert!(w.check(Some(&q(1, Some(true), now_s + 60))));
        // Con cupo al apuntarla (se equivocó): no enseguida...
        let mut w = Wait::new("s", None, T0, Some(&q(1, Some(true), now_s - 10)));
        assert!(!w.check(Some(&q(1, Some(true), now_s + 60))));
        // ...sí si luego se queda sin él y vuelve a tenerlo...
        let mut x = w.clone();
        assert!(!x.check(Some(&q(1, Some(false), now_s + 120))));
        assert!(x.check(Some(&q(1, Some(true), now_s + 180))));
        // ...o con una medida de 10 min después de apuntarla (no la hora de ahora).
        assert!(!w.check(Some(&q(1, Some(true), now_s + 599))));
        assert!(w.check(Some(&q(1, Some(true), now_s + 600))));
        // Otra cuenta con cupo (cambio automático o a mano): enseguida; sin cupo, no.
        let mut w = Wait::new("s", None, T0, Some(&q(1, Some(false), now_s)));
        assert!(!w.check(Some(&q(2, Some(false), now_s + 30))));
        assert!(!w.check(Some(&q(2, None, now_s + 30))), "sin medir aún");
        assert!(w.check(Some(&q(2, Some(true), now_s + 40))));
        // Una cuenta sin cupo que no es la suya no la da por llena.
        let mut w = Wait::new("s", None, T0, Some(&q(1, Some(true), now_s)));
        assert!(!w.check(Some(&q(2, Some(false), now_s + 30))));
        assert!(!w.full);
        // Sin saber la cuenta al apuntarla: la primera que se sepa es la de entonces.
        let mut w = Wait::new("s", None, T0, None);
        assert!(!w.check(Some(&q(3, Some(true), now_s + 30))));
        assert_eq!(w.account, Some(3));
        assert!(w.check(Some(&q(4, Some(true), now_s + 40))));
    }

    #[test]
    fn the_turn_that_called_it_does_not_count_as_resuming() {
        let mut w = Wait::new("s", None, T0, None);
        assert!(!w.stopped());
        // Aún en el turno en el que la llamó.
        assert!(!w.resumed_alone(true, 5));
        assert!(!w.resumed_alone(true, 5));
        // Se para: línea base.
        assert!(!w.resumed_alone(false, 7));
        assert!(w.stopped());
        assert_eq!(w.idle_at, Some(7));
        assert!(!w.resumed_alone(false, 7));
        // Trabaja otra vez, o acabó un turno corto entre dos vueltas: la retomó el usuario.
        assert!(w.clone().resumed_alone(true, 7));
        assert!(w.resumed_alone(false, 9));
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
        let m = wake_msg("s1", "obra", &q(2, Some(true), 0), Some("paso 3"), T0);
        assert_eq!((m.from.as_str(), m.from_id.as_str()), ("nido", "nido"));
        assert_eq!(
            m.text,
            "[nido] Usage is available again (account 2, c2@example.com): continue with what \
             you were doing. This answers your own earlier wait_quota call. Your note from \
             then: paso 3"
        );
        let n = m.notice.unwrap();
        assert_eq!((n.event.as_str(), n.session.as_str()), (EVENT, "s1"));
        assert_eq!(n.session_name, "obra");
        assert_eq!(n.time, crate::subscriptions::time(T0));
        assert!(!wake_text(&q(2, Some(true), 0), None).contains("note"));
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
}
