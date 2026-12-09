//! Las suscripciones entre sesiones (herramientas `subscribe`, `unsubscribe` y `subscriptions`
//! del MCP): una sesión pide que nido le avise cuando a otra le pase algo (acaba su turno,
//! pregunta, arranca, se para, se para por el límite, acaba un subagente). El aviso le llega por
//! su channel como un mensaje de nido (`from="nido"`), o se queda en su bandeja si está parada.
//!
//! Se guardan en el equipo de la sesión observada (es quien ve sus cambios), en
//! `<datos>/subscriptions.json`, junto al registro: sobreviven a un reinicio de nido. La suscrita
//! puede ser de otro equipo del grupo: su aviso vuelve allí por el canal entre equipos.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Lo más que puede tener suscrito una sesión (en cada equipo).
pub const MAX_PER_SUBSCRIBER: usize = 50;

/// Lo que puede pedir quien se suscribe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// Pasa de trabajando a parada esperando: acabó lo que tenía en marcha.
    TurnDone,
    /// Espera una respuesta, un permiso o que se apruebe un plan.
    Question,
    Started,
    /// Se para o se cae.
    Stopped,
    /// Se para por el límite de uso, o porque la conversación era de otra cuenta.
    Limit,
    /// Acaba uno de sus subagentes (en primer o segundo plano).
    SubagentDone,
}

impl Event {
    pub const ALL: [Event; 6] = [
        Event::TurnDone,
        Event::Question,
        Event::Started,
        Event::Stopped,
        Event::Limit,
        Event::SubagentDone,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Event::TurnDone => "turn_done",
            Event::Question => "question",
            Event::Started => "started",
            Event::Stopped => "stopped",
            Event::Limit => "limit",
            Event::SubagentDone => "subagent_done",
        }
    }

    pub fn parse(s: &str) -> Option<Event> {
        Event::ALL.into_iter().find(|e| e.name() == s.trim())
    }
}

/// Los eventos que pide quien se suscribe: al menos uno, todos conocidos, sin repetir (en el
/// orden en que vienen). El error, en español (sale traducido).
pub fn parse_events(names: &[String]) -> Result<Vec<Event>, String> {
    let mut out = Vec::new();
    for n in names {
        let e = Event::parse(n).ok_or_else(|| {
            let all: Vec<&str> = Event::ALL.iter().map(|e| e.name()).collect();
            format!(
                "evento desconocido «{}» (son: {})",
                n.trim(),
                all.join(", ")
            )
        })?;
        if !out.contains(&e) {
            out.push(e);
        }
    }
    if out.is_empty() {
        return Err("falta al menos un evento".into());
    }
    Ok(out)
}

/// La sesión suscrita: una de este equipo (`machine: None`) o de otro del grupo (su id en el
/// grupo, el de su clave: nunca lo que diga ella).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Subscriber {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    pub id: String,
    /// Su nombre (para enseñarlo; no cuenta para saber quién es).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

impl Subscriber {
    /// ¿Es la misma sesión? Por su equipo y su id, no por el nombre.
    pub fn same(&self, o: &Subscriber) -> bool {
        self.machine == o.machine && self.id == o.id
    }
}

/// Una suscripción.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sub {
    pub id: String,
    /// La sesión observada (de este equipo).
    pub target: String,
    pub by: Subscriber,
    pub events: Vec<Event>,
    /// Sin ella, un solo aviso; con ella, hasta darse de baja o borrarse una de las dos.
    #[serde(default)]
    pub persistent: bool,
    /// Desde cuándo (ms).
    pub since: u64,
}

/// No se pudo dar de alta.
#[derive(Debug, PartialEq, Eq)]
pub struct TooMany;

pub struct Subscriptions {
    path: PathBuf,
    subs: Mutex<Vec<Sub>>,
}

impl Subscriptions {
    /// Las de `path`; si no está, ninguna. Si está rota, se aparta (para mirarla) y se empieza
    /// sin ninguna: si no, se pisaría al guardar.
    pub fn load(path: PathBuf) -> Self {
        let subs = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                let bad = path.with_extension("json.bad");
                eprintln!(
                    "nido: las suscripciones {} están rotas ({e}); se apartan a {}",
                    path.display(),
                    bad.display()
                );
                if let Err(e) = std::fs::rename(&path, &bad) {
                    eprintln!("nido: no se pudieron apartar las suscripciones rotas: {e}");
                }
                Vec::new()
            }),
            Err(_) => Vec::new(),
        };
        Self {
            path,
            subs: Mutex::new(subs),
        }
    }

    fn save(&self, subs: &[Sub]) {
        let body = match serde_json::to_vec_pretty(subs) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("nido: no se pudieron guardar las suscripciones: {e}");
                return;
            }
        };
        if let Some(dir) = self.path.parent()
            && let Err(e) = std::fs::create_dir_all(dir)
        {
            eprintln!("nido: no se pudieron guardar las suscripciones: {e}");
            return;
        }
        if let Err(e) = crate::sys::write_private_atomic(&self.path, &body) {
            eprintln!("nido: no se pudieron guardar las suscripciones: {e}");
        }
    }

    /// Cambia la lista con `f` y la guarda si `f` dice que cambió.
    fn edit<T>(&self, f: impl FnOnce(&mut Vec<Sub>) -> (bool, T)) -> T {
        let mut subs = self.subs.lock().expect("suscripciones");
        let (changed, out) = f(&mut subs);
        if changed {
            self.save(&subs);
        }
        out
    }

    /// Da de alta una suscripción de `by` a la sesión de aquí `target`.
    pub fn add(
        &self,
        target: &str,
        by: Subscriber,
        events: Vec<Event>,
        persistent: bool,
        now: u64,
    ) -> Result<Sub, TooMany> {
        self.edit(|subs| {
            if subs.iter().filter(|s| s.by.same(&by)).count() >= MAX_PER_SUBSCRIBER {
                return (false, Err(TooMany));
            }
            let id = loop {
                let id = crate::registry::new_id();
                if !subs.iter().any(|s| s.id == id) {
                    break id;
                }
            };
            let sub = Sub {
                id,
                target: target.to_owned(),
                by,
                events,
                persistent,
                since: now,
            };
            subs.push(sub.clone());
            (true, Ok(sub))
        })
    }

    /// Las de `by`, de la más antigua a la más nueva.
    pub fn of(&self, by: &Subscriber) -> Vec<Sub> {
        let subs = self.subs.lock().expect("suscripciones");
        subs.iter().filter(|s| s.by.same(by)).cloned().collect()
    }

    /// Todas (para la tarea de fondo).
    pub fn all(&self) -> Vec<Sub> {
        self.subs.lock().expect("suscripciones").clone()
    }

    /// Da de baja la suscripción `id` de `by` (la de otra, no). ¿Estaba?
    pub fn remove(&self, by: &Subscriber, id: &str) -> bool {
        self.edit(|subs| {
            let before = subs.len();
            subs.retain(|s| !(s.id == id.trim() && s.by.same(by)));
            let gone = subs.len() != before;
            (gone, gone)
        })
    }

    /// Da de baja todas las de `by` a la sesión `target`. Cuántas.
    pub fn remove_target(&self, by: &Subscriber, target: &str) -> usize {
        self.retain(|s| !(s.target == target && s.by.same(by)))
    }

    /// Una sesión de aquí que ya no está: fuera las que la observan y las suyas.
    pub fn forget_session(&self, id: &str) -> usize {
        self.retain(|s| s.target != id && !(s.by.machine.is_none() && s.by.id == id))
    }

    /// Una suscrita que ya no está (su equipo dijo que no existe): fuera las suyas.
    pub fn forget_subscriber(&self, by: &Subscriber) -> usize {
        self.retain(|s| !s.by.same(by))
    }

    /// Se queda con las que cumplen `keep`. Cuántas se quitaron.
    fn retain(&self, keep: impl Fn(&Sub) -> bool) -> usize {
        self.edit(|subs| {
            let before = subs.len();
            subs.retain(|s| keep(s));
            let gone = before - subs.len();
            (gone > 0, gone)
        })
    }

    /// Las sesiones observadas.
    pub fn targets(&self) -> HashSet<String> {
        let subs = self.subs.lock().expect("suscripciones");
        subs.iter().map(|s| s.target.clone()).collect()
    }

    /// ¿Alguna observa `target` con alguno de `events`?
    pub fn wanted(&self, target: &str, events: &[Event]) -> bool {
        let subs = self.subs.lock().expect("suscripciones");
        subs.iter()
            .any(|s| s.target == target && s.events.iter().any(|e| events.contains(e)))
    }

    /// A quién avisar de algo que le pasó a `target`: `choices`, de más a menos concreto (p. ej.
    /// el límite y, si no lo pidió, el fin del turno). Cada suscrita, una vez, con el primero de
    /// `choices` que pida alguna de sus suscripciones a `target`. Las de un solo aviso que han
    /// casado se gastan aquí (cuentan como dadas al encolarse).
    pub fn take(&self, target: &str, choices: &[Event]) -> Vec<(Subscriber, Event)> {
        self.edit(|subs| {
            let mut out: Vec<(Subscriber, usize)> = Vec::new();
            let mut spent = Vec::new();
            for (i, s) in subs.iter().enumerate() {
                if s.target != target {
                    continue;
                }
                let Some(rank) = choices.iter().position(|c| s.events.contains(c)) else {
                    continue;
                };
                if !s.persistent {
                    spent.push(i);
                }
                match out.iter_mut().find(|(b, _)| b.same(&s.by)) {
                    Some((_, r)) => *r = (*r).min(rank),
                    None => out.push((s.by.clone(), rank)),
                }
            }
            for i in spent.iter().rev() {
                subs.remove(*i);
            }
            let out = out.into_iter().map(|(b, r)| (b, choices[r])).collect();
            (!spent.is_empty(), out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn here(id: &str) -> Subscriber {
        Subscriber {
            machine: None,
            id: id.into(),
            name: format!("nombre-{id}"),
        }
    }

    fn there(machine: &str, id: &str) -> Subscriber {
        Subscriber {
            machine: Some(machine.into()),
            id: id.into(),
            name: String::new(),
        }
    }

    fn store() -> (tempfile::TempDir, Subscriptions) {
        let dir = tempfile::tempdir().unwrap();
        let s = Subscriptions::load(dir.path().join("datos/subscriptions.json"));
        (dir, s)
    }

    #[test]
    fn events_are_known_at_least_one_and_not_repeated() {
        let v = |names: &[&str]| -> Vec<String> { names.iter().map(|s| s.to_string()).collect() };
        assert_eq!(
            parse_events(&v(&["turn_done", "question", "turn_done"])),
            Ok(vec![Event::TurnDone, Event::Question])
        );
        assert_eq!(
            parse_events(&v(&["started", "stopped", "limit", "subagent_done"])),
            Ok(vec![
                Event::Started,
                Event::Stopped,
                Event::Limit,
                Event::SubagentDone
            ])
        );
        assert_eq!(parse_events(&[]), Err("falta al menos un evento".into()));
        let e = parse_events(&v(&["turn_done", "done"])).unwrap_err();
        assert!(e.starts_with("evento desconocido «done»"), "{e}");
        assert!(e.contains("subagent_done"), "{e}");
        // Se guardan y se leen por su nombre.
        assert_eq!(
            serde_json::to_value(Event::SubagentDone).unwrap(),
            "subagent_done"
        );
    }

    #[test]
    fn add_list_and_remove_only_ones_own() {
        let (_d, s) = store();
        let a = s
            .add("obs", here("a"), vec![Event::TurnDone], false, 1)
            .unwrap();
        let b = s
            .add("obs", there("mac-id", "a"), vec![Event::Started], true, 2)
            .unwrap();
        assert_ne!(a.id, b.id);
        // La de otro equipo con el mismo id es otra.
        assert_eq!(s.of(&here("a")), vec![a.clone()]);
        assert_eq!(s.of(&there("mac-id", "a")), vec![b.clone()]);
        // El nombre no cuenta.
        assert_eq!(
            s.of(&Subscriber {
                name: "otro".into(),
                ..here("a")
            })
            .len(),
            1
        );
        // La de otra no se puede quitar.
        assert!(!s.remove(&here("a"), &b.id));
        assert!(s.remove(&here("a"), &a.id));
        assert!(!s.remove(&here("a"), &a.id));
        assert_eq!(s.all(), vec![b]);
    }

    #[test]
    fn remove_by_session() {
        let (_d, s) = store();
        for t in ["x", "x", "y"] {
            s.add(t, here("a"), vec![Event::Stopped], true, 0).unwrap();
        }
        s.add("x", here("b"), vec![Event::Stopped], true, 0)
            .unwrap();
        assert_eq!(s.remove_target(&here("a"), "x"), 2);
        assert_eq!(s.remove_target(&here("a"), "x"), 0);
        let left: Vec<(String, String)> =
            s.all().into_iter().map(|x| (x.target, x.by.id)).collect();
        assert_eq!(left, [("y".into(), "a".into()), ("x".into(), "b".into())]);
    }

    #[test]
    fn at_most_50_per_subscriber() {
        let (_d, s) = store();
        for _ in 0..MAX_PER_SUBSCRIBER {
            s.add("x", here("a"), vec![Event::Started], true, 0)
                .unwrap();
        }
        assert_eq!(
            s.add("y", here("a"), vec![Event::Started], true, 0),
            Err(TooMany)
        );
        // Las demás, aparte.
        assert!(
            s.add("x", there("mac-id", "a"), vec![Event::Started], true, 0)
                .is_ok()
        );
    }

    #[test]
    fn survive_a_restart_and_a_broken_file_is_set_aside() {
        let (d, s) = store();
        let a = s
            .add("x", there("mac-id", "a"), vec![Event::Limit], true, 7)
            .unwrap();
        let path = d.path().join("datos/subscriptions.json");
        let again = Subscriptions::load(path.clone());
        assert_eq!(again.all(), vec![a]);
        std::fs::write(&path, "{roto").unwrap();
        let broken = Subscriptions::load(path.clone());
        assert!(broken.all().is_empty());
        assert!(path.with_extension("json.bad").exists());
    }

    #[test]
    fn forgetting_a_session_removes_both_sides() {
        let (_d, s) = store();
        s.add("x", here("a"), vec![Event::Started], true, 0)
            .unwrap();
        s.add("a", here("y"), vec![Event::Started], true, 0)
            .unwrap();
        s.add("x", there("mac-id", "a"), vec![Event::Started], true, 0)
            .unwrap();
        s.add("y", here("b"), vec![Event::Started], true, 0)
            .unwrap();
        // `a` de aquí: la que observa y la que la observa; la de otro equipo con su id, no.
        assert_eq!(s.forget_session("a"), 2);
        assert_eq!(s.all().len(), 2);
        assert_eq!(s.forget_subscriber(&there("mac-id", "a")), 1);
        assert_eq!(s.all().len(), 1);
        assert_eq!(s.targets(), HashSet::from(["y".to_owned()]));
    }

    #[test]
    fn one_notice_per_subscriber_and_one_shots_are_spent() {
        let (_d, s) = store();
        // `a`: una persistente del fin de turno y una de un solo aviso del límite.
        s.add("x", here("a"), vec![Event::TurnDone], true, 0)
            .unwrap();
        s.add("x", here("a"), vec![Event::Limit], false, 0).unwrap();
        // `b`: solo del fin de turno, de un solo aviso; `c`: de otra cosa.
        s.add(
            "x",
            here("b"),
            vec![Event::TurnDone, Event::Question],
            false,
            0,
        )
        .unwrap();
        s.add("x", here("c"), vec![Event::Started], false, 0)
            .unwrap();
        assert!(s.wanted("x", &[Event::Limit]));
        assert!(!s.wanted("x", &[Event::SubagentDone]));
        assert!(!s.wanted("y", &[Event::Started]));
        // Se para por el límite: `a`, una vez y por el límite; `b`, por el fin de turno.
        let got = s.take("x", &[Event::Limit, Event::TurnDone]);
        assert_eq!(
            got,
            [(here("a"), Event::Limit), (here("b"), Event::TurnDone)]
        );
        // Gastadas las de un solo aviso que casaron; la de `c` sigue.
        let left: Vec<(String, Vec<Event>)> =
            s.all().into_iter().map(|x| (x.by.id, x.events)).collect();
        assert_eq!(
            left,
            [
                ("a".into(), vec![Event::TurnDone]),
                ("c".into(), vec![Event::Started])
            ]
        );
        // Otra vez: solo la persistente.
        assert_eq!(
            s.take("x", &[Event::Limit, Event::TurnDone]),
            [(here("a"), Event::TurnDone)]
        );
        assert!(s.take("x", &[Event::Question]).is_empty());
        assert!(s.take("otra", &[Event::Started]).is_empty());
    }
}
