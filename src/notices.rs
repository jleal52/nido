//! Los avisos de emparejado y de equipos nuevos que no se pudieron mandar (sin hub o sin
//! teléfono con avisos): se guardan en disco y salen en cuanto se pueda. Son la única señal de
//! que una sesión ha emparejado algo a escondidas, así que no se pierden; pero tienen tope
//! (`MAX`, los más viejos fuera) y caducan (`TTL`).

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Cuántos se guardan como mucho.
pub const MAX: usize = 20;
/// Cuánto se guarda uno.
pub const TTL: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub title: String,
    pub body: String,
    /// Cuándo pasó (ms).
    pub at: u64,
}

pub struct Pending {
    path: PathBuf,
    list: Mutex<Vec<Notice>>,
}

fn fresh(n: &Notice, now: u64) -> bool {
    now.saturating_sub(n.at) < TTL.as_millis() as u64
}

impl Pending {
    /// Lo guardado en `path` (sin los caducados). Si no se entiende, se empieza de cero.
    pub fn load(path: PathBuf) -> Self {
        let now = crate::registry::now_ms();
        let mut list: Vec<Notice> = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        list.retain(|n| fresh(n, now));
        Self {
            path,
            list: Mutex::new(list),
        }
    }

    fn save(&self, list: &[Notice]) {
        let r = if list.is_empty() {
            match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            serde_json::to_vec_pretty(list)
                .map_err(std::io::Error::other)
                .and_then(|b| crate::sys::write_private_atomic(&self.path, &b))
        };
        if let Err(e) = r {
            eprintln!("nido: no se pudieron guardar los avisos pendientes: {e}");
        }
    }

    /// Lo guarda para mandarlo luego; con más de `MAX`, se van los más viejos.
    pub fn add(&self, n: Notice) {
        let now = crate::registry::now_ms();
        let mut list = self.list.lock().expect("avisos pendientes");
        list.retain(|n| fresh(n, now));
        list.push(n);
        let extra = list.len().saturating_sub(MAX);
        list.drain(..extra);
        self.save(&list);
    }

    /// Los que hay que mandar ya (sin los caducados); quedan fuera.
    pub fn take(&self) -> Vec<Notice> {
        let now = crate::registry::now_ms();
        let mut list = self.list.lock().expect("avisos pendientes");
        if list.is_empty() {
            return Vec::new();
        }
        let out: Vec<Notice> = list.drain(..).filter(|n| fresh(n, now)).collect();
        self.save(&list);
        out
    }

    pub fn is_empty(&self) -> bool {
        self.list.lock().expect("avisos pendientes").is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(body: &str, at: u64) -> Notice {
        Notice {
            title: "Dispositivo emparejado".into(),
            body: body.into(),
            at,
        }
    }

    #[test]
    fn pending_notices_survive_have_a_cap_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("avisos-pendientes.json");
        let now = crate::registry::now_ms();
        let p = Pending::load(path.clone());
        assert!(p.is_empty());
        for i in 0..MAX + 5 {
            p.add(notice(&format!("tel {i}"), now));
        }
        // Al volver a arrancar siguen ahí; con tope, sin los más viejos.
        let again = Pending::load(path.clone());
        let got = again.take();
        assert_eq!(got.len(), MAX);
        assert_eq!(got[0].body, "tel 5");
        assert!(again.is_empty() && !path.exists());
        assert!(Pending::load(path.clone()).take().is_empty());
        // Uno caducado no sale, ni al cargar ni al tomarlos.
        let old = now - TTL.as_millis() as u64 - 1;
        p.take();
        p.add(notice("viejo", old));
        p.add(notice("nuevo", now));
        assert_eq!(
            Pending::load(path.clone()).take(),
            vec![notice("nuevo", now)]
        );
        p.take();
        p.add(notice("viejo", old));
        assert!(p.take().is_empty());
    }
}
