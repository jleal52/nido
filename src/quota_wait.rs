//! Esperar a que haya cupo (`wait_quota`): una sesión que se para porque se le acaba el uso lo
//! dice antes, y nido la despierta una vez cuando la cuenta activa de su equipo vuelve a tener
//! cupo (se reinicia la ventana que estaba al límite, o se pasa a otra cuenta con cupo, sola o a
//! mano). Una espera por sesión, en `<datos>/quota_waits.json`, en el equipo de la sesión.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::accounts::Quota;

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
}
