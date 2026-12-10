//! Registro de sesiones: qué hay, dónde y cómo volver a abrirlas.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// El Claude que corre en la sesión (como orden de arranque o lanzado a mano en una shell).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeLink {
    /// La conversación: `claude --resume <session_id>` la retoma.
    pub session_id: String,
    /// `CLAUDE_CONFIG_DIR` con el que corría (perfil de cswap); `None` es `~/.claude`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<PathBuf>,
    /// Cuenta de cswap con la que se creó la sesión (antiguo: ya no se crean así).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Lanzado a mano dentro de una shell: al restaurar se abre la shell y se escribe en ella.
    #[serde(default)]
    pub inside_shell: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub cwd: PathBuf,
    /// Orden de arranque y argumentos (sin shell de por medio).
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<(String, String)>,
    pub autostart: bool,
    /// Segundos desde 1970.
    pub created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<ClaudeLink>,
    /// Carpeta lógica para agruparla en la web (nada en disco).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Cuándo terminó de trabajar por última vez (ms desde 1970; 0: nunca).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub finished: u64,
    /// Cuándo se paró por última vez (ms desde 1970; 0: no se sabe, p. ej. parada antes de que
    /// nido lo apuntara).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub stopped: u64,
    /// Cuándo la vio el usuario por última vez (ms). Terminó después: «sin leer».
    #[serde(default, skip_serializing_if = "is_zero")]
    pub seen: u64,
    /// Quién la abrió con el MCP de nido (`equipo/id`); `None`: el usuario.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_by: Option<String>,
    /// Alertas que mandó (las 10 últimas). Sin leer: `at` > `seen`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alerts: Vec<AlertRec>,
    /// Una sesión de Claude con utebo/ia (y su modelo); `None`: con la cuenta de Claude. No
    /// cambia: su conversación vive en otra configuración (`~/.claude-ia`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<crate::utebo::Provider>,
    /// Privilegiada (la marca el usuario, solo en sesiones de Claude): arranca sin permisos
    /// (`--dangerously-skip-permissions`, ver `claude::with_privilege`) y puede leer la pantalla,
    /// contestar, escribir y pulsar teclas en las demás sesiones del grupo que no lo son.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub privileged: bool,
    /// El navegador que eligió con `select_browser` (su id; ver `browser.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
}

/// Una nota que mandó la sesión al usuario: una alerta (`alert`) o, con `kind`, un envío o un
/// secreto sin contestar. Los clientes de antes las enseñan todas como alertas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertRec {
    pub text: String,
    /// ms desde 1970.
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<NoteKind>,
    /// El envío (`outbox`), si lo es.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
}

/// Qué es una nota de la sesión que no es una alerta (`alert`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteKind {
    /// Un texto para copiar (`clipboard`).
    Clipboard,
    /// Un fichero (`send_file`).
    File,
    /// Un secreto que nadie contestó (`secret`).
    Secret,
}

/// Alertas que se guardan por sesión.
const MAX_ALERTS: usize = 10;

pub(crate) fn is_zero(v: &u64) -> bool {
    *v == 0
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    sessions: Vec<Session>,
    /// Orden de las carpetas en la web (las que no estén, detrás).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<String>,
}

pub struct Registry {
    path: PathBuf,
    sessions: Vec<Session>,
    folders: Vec<String>,
}

#[derive(Debug)]
pub enum RegistryError {
    Io(io::Error),
    BadName(String),
    BadFolder(String),
    NameTaken(String),
    NotFound(String),
    /// «nido»: es quien firma sus avisos (`from="nido"`); una sesión no se puede llamar así.
    Reserved(String),
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegistryError::Io(e) => write!(f, "{e}"),
            RegistryError::BadName(n) => {
                write!(
                    f,
                    "nombre no válido: {n:?} (letras, números, «-», «_» o «.»; hasta 64)"
                )
            }
            RegistryError::BadFolder(n) => {
                write!(f, "carpeta no válida: {n:?} (hasta 64 caracteres, sin «/»)")
            }
            RegistryError::NameTaken(n) => write!(f, "ya hay una sesión llamada {n:?}"),
            RegistryError::NotFound(n) => write!(f, "no hay ninguna sesión {n:?}"),
            RegistryError::Reserved(n) => {
                write!(
                    f,
                    "el nombre {n:?} está reservado: lo usa nido para sus avisos"
                )
            }
        }
    }
}

impl std::error::Error for RegistryError {}

impl From<io::Error> for RegistryError {
    fn from(e: io::Error) -> Self {
        RegistryError::Io(e)
    }
}

/// El nombre con el que nido firma sus avisos: ninguna sesión se puede llamar así.
pub const RESERVED_NAME: &str = "nido";

fn reserved(name: &str) -> bool {
    name.eq_ignore_ascii_case(RESERVED_NAME)
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 64
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.starts_with(['-', '.'])
}

/// Una carpeta: texto libre de una línea, sin «/» (de momento no hay subcarpetas).
pub fn valid_folder(folder: &str) -> bool {
    let f = folder.trim();
    !f.is_empty()
        && f.chars().count() <= 64
        && f == folder
        && !f.contains('/')
        && !f.chars().any(char::is_control)
}

pub fn new_id() -> String {
    let mut b = [0u8; 4];
    getrandom::fill(&mut b).expect("sin aleatoriedad del sistema");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Milisegundos desde 1970 (para «terminó» y «visto», que no deben empatar en el mismo segundo).
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Registry {
    /// Sin fichero, registro vacío.
    pub fn load(path: &Path) -> Result<Self, RegistryError> {
        let file = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice::<File>(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => File::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            path: path.to_owned(),
            sessions: file.sessions,
            folders: file.folders,
        })
    }

    /// Escribe en un temporal y lo renombra: nunca queda un registro a medias.
    pub fn save(&self) -> Result<(), RegistryError> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(&File {
            sessions: self.sessions.clone(),
            folders: self.folders.clone(),
        })
        .map_err(io::Error::other)?;
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut f = opts.open(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    pub fn get(&self, id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    pub fn by_name(&self, name: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.name == name)
    }

    /// Por id o por nombre.
    pub fn find(&self, key: &str) -> Option<&Session> {
        self.get(key).or_else(|| self.by_name(key))
    }

    pub fn add(&mut self, session: Session) -> Result<Session, RegistryError> {
        if !valid_name(&session.name) {
            return Err(RegistryError::BadName(session.name));
        }
        if reserved(&session.name) {
            return Err(RegistryError::Reserved(session.name));
        }
        if self.by_name(&session.name).is_some() {
            return Err(RegistryError::NameTaken(session.name));
        }
        if let Some(f) = session.folder.as_deref().filter(|f| !valid_folder(f)) {
            return Err(RegistryError::BadFolder(f.to_owned()));
        }
        self.sessions.push(session.clone());
        self.save()?;
        Ok(session)
    }

    pub fn update(
        &mut self,
        id: &str,
        f: impl FnOnce(&mut Session),
    ) -> Result<Session, RegistryError> {
        let idx = self
            .sessions
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(|| RegistryError::NotFound(id.to_owned()))?;
        let mut updated = self.sessions[idx].clone();
        f(&mut updated);
        if let Some(f) = updated.folder.as_deref().filter(|f| !valid_folder(f)) {
            return Err(RegistryError::BadFolder(f.to_owned()));
        }
        if updated.name != self.sessions[idx].name {
            if !valid_name(&updated.name) {
                return Err(RegistryError::BadName(updated.name));
            }
            if reserved(&updated.name) {
                return Err(RegistryError::Reserved(updated.name));
            }
            if self.by_name(&updated.name).is_some() {
                return Err(RegistryError::NameTaken(updated.name));
            }
        }
        self.sessions[idx] = updated.clone();
        self.save()?;
        Ok(updated)
    }

    /// Añade una nota y deja solo las `MAX_ALERTS` últimas.
    pub fn add_note(
        &mut self,
        id: &str,
        text: &str,
        at: u64,
        kind: Option<NoteKind>,
        item: Option<String>,
    ) -> Result<(), RegistryError> {
        self.update(id, |s| {
            s.alerts.push(AlertRec {
                text: text.to_owned(),
                at,
                kind,
                item: item.clone(),
            });
            let extra = s.alerts.len().saturating_sub(MAX_ALERTS);
            s.alerts.drain(..extra);
        })?;
        Ok(())
    }

    /// Quita las notas del envío `item` (el usuario lo quitó): que no sigan sin leer ni saquen
    /// popup de algo que ya no está. `false` si no tenía ninguna.
    pub fn drop_item_notes(&mut self, id: &str, item: &str) -> Result<bool, RegistryError> {
        let has = |s: &Session| s.alerts.iter().any(|a| a.item.as_deref() == Some(item));
        if !self.get(id).is_some_and(has) {
            return Ok(false);
        }
        self.update(id, |s| s.alerts.retain(|a| a.item.as_deref() != Some(item)))?;
        Ok(true)
    }

    /// Añade una alerta (una nota sin tipo).
    pub fn add_alert(&mut self, id: &str, text: &str, at: u64) -> Result<(), RegistryError> {
        self.add_note(id, text, at, None, None)
    }

    /// Orden de las carpetas tal como lo dejó el usuario.
    pub fn folders(&self) -> &[String] {
        &self.folders
    }

    pub fn set_folder_order(&mut self, order: Vec<String>) -> Result<(), RegistryError> {
        let mut seen = std::collections::HashSet::new();
        self.folders = order
            .into_iter()
            .filter(|f| valid_folder(f) && seen.insert(f.clone()))
            .collect();
        self.save()
    }

    /// Pone delante, en este orden, las sesiones de `ids`; las demás siguen detrás como estaban.
    pub fn reorder(&mut self, ids: &[String]) -> Result<(), RegistryError> {
        let mut rest = std::mem::take(&mut self.sessions);
        let mut ordered = Vec::with_capacity(rest.len());
        for id in ids {
            if let Some(i) = rest.iter().position(|s| &s.id == id) {
                ordered.push(rest.remove(i));
            }
        }
        ordered.extend(rest);
        self.sessions = ordered;
        self.save()
    }

    /// Renombra una carpeta (vacío: la deshace) en todas sus sesiones y en el orden, de una vez.
    pub fn rename_folder(&mut self, from: &str, to: &str) -> Result<usize, RegistryError> {
        let to = to.trim();
        if !to.is_empty() && !valid_folder(to) {
            return Err(RegistryError::BadFolder(to.to_owned()));
        }
        let new = (!to.is_empty()).then(|| to.to_owned());
        let mut n = 0;
        for s in self
            .sessions
            .iter_mut()
            .filter(|s| s.folder.as_deref() == Some(from))
        {
            s.folder.clone_from(&new);
            n += 1;
        }
        match (self.folders.iter().position(|f| f == from), &new) {
            (Some(i), Some(t)) if !self.folders.contains(t) => self.folders[i] = t.clone(),
            (Some(i), _) => {
                self.folders.remove(i);
            }
            (None, _) => {}
        }
        self.save()?;
        Ok(n)
    }

    pub fn remove(&mut self, id: &str) -> Result<Session, RegistryError> {
        let idx = self
            .sessions
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(|| RegistryError::NotFound(id.to_owned()))?;
        let removed = self.sessions.remove(idx);
        self.save()?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(name: &str) -> Session {
        Session {
            id: new_id(),
            name: name.into(),
            cwd: "/tmp".into(),
            argv: vec!["bash".into()],
            env: vec![],
            autostart: true,
            created: now(),
            claude: None,
            folder: None,
            finished: 0,
            stopped: 0,
            seen: 0,
            opened_by: None,
            alerts: vec![],
            provider: None,
            privileged: false,
            browser: None,
        }
    }

    #[test]
    fn saves_and_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nido/sessions.json");
        let mut r = Registry::load(&path).unwrap();
        assert!(r.sessions().is_empty());
        let mut s = session("proyecto-api");
        s.claude = Some(ClaudeLink {
            session_id: "fc88cfd5-bea9-4ea4-b5da-5dcb4efbfdd6".into(),
            config_dir: Some("/perfil".into()),
            account: None,
            inside_shell: true,
        });
        r.add(s.clone()).unwrap();
        let r = Registry::load(&path).unwrap();
        assert_eq!(r.sessions(), [s.clone()]);
        assert_eq!(r.find("proyecto-api").unwrap().id, s.id);
        assert_eq!(r.find(&s.id).unwrap().name, "proyecto-api");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn stop_time_is_kept_and_old_sessions_have_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Registry::load(&dir.path().join("s.json")).unwrap();
        let s = r.add(session("api")).unwrap();
        assert_eq!(s.stopped, 0);
        r.update(&s.id, |x| x.stopped = 1234).unwrap();
        let back = Registry::load(&dir.path().join("s.json")).unwrap();
        assert_eq!(back.get(&s.id).unwrap().stopped, 1234);
        // Sin hora no se escribe, y las de antes (sin el campo) se leen con 0.
        let json = serde_json::to_string(&session("x")).unwrap();
        assert!(!json.contains("stopped"), "{json}");
    }

    /// Una sesión de utebo/ia lleva su marca (`{kind: "utebo", model}`); las de antes, sin el
    /// campo, son de Claude.
    #[test]
    fn utebo_sessions_are_marked_and_old_ones_are_claude() {
        use crate::utebo::Provider;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let mut r = Registry::load(&path).unwrap();
        let mut s = session("ia");
        s.provider = Some(Provider::Utebo {
            model: "glm".into(),
        });
        let s = r.add(s).unwrap();
        let back = Registry::load(&path).unwrap();
        assert_eq!(back.get(&s.id).unwrap(), &s);
        let json: serde_json::Value = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["provider"],
            serde_json::json!({"kind": "utebo", "model": "glm"})
        );
        // Sin marca no se escribe, y la de antes se lee sin ella.
        let mut old = serde_json::to_value(session("vieja")).unwrap();
        assert!(old.get("provider").is_none(), "{old}");
        old.as_object_mut().unwrap().remove("provider");
        let old: Session = serde_json::from_value(old).unwrap();
        assert_eq!(old.provider, None);
    }

    #[test]
    fn the_privilege_mark_is_kept_and_old_sessions_have_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Registry::load(&dir.path().join("s.json")).unwrap();
        let s = r.add(session("directora")).unwrap();
        assert!(!s.privileged);
        r.update(&s.id, |x| x.privileged = true).unwrap();
        let back = Registry::load(&dir.path().join("s.json")).unwrap();
        assert!(back.get(&s.id).unwrap().privileged);
        // Sin la marca no se escribe, y las de antes (sin el campo) no la tienen.
        let json = serde_json::to_value(session("x")).unwrap();
        assert!(json.get("privileged").is_none(), "{json}");
        let old: Session = serde_json::from_value(json).unwrap();
        assert!(!old.privileged);
    }

    #[test]
    fn names_are_unique_and_valid() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Registry::load(&dir.path().join("s.json")).unwrap();
        let a = r.add(session("uno")).unwrap();
        r.add(session("dos")).unwrap();
        assert!(matches!(
            r.add(session("uno")),
            Err(RegistryError::NameTaken(_))
        ));
        for bad in ["", "-x", ".x", "con espacio", "a/b", &"x".repeat(65)] {
            assert!(
                matches!(r.add(session(bad)), Err(RegistryError::BadName(_))),
                "{bad:?}"
            );
        }
        assert!(valid_name("niño_2.0"));
        assert!(matches!(
            r.update(&a.id, |s| s.name = "dos".into()),
            Err(RegistryError::NameTaken(_))
        ));
        // «nido» firma los avisos de nido: ninguna sesión se llama así.
        for n in ["nido", "Nido"] {
            assert!(matches!(r.add(session(n)), Err(RegistryError::Reserved(_))));
            assert!(matches!(
                r.update(&a.id, |s| s.name = n.into()),
                Err(RegistryError::Reserved(_))
            ));
        }
        assert_eq!(
            crate::i18n::english(&RegistryError::Reserved("nido".into()).to_string()),
            "the name \"nido\" is reserved: nido uses it for its notices"
        );
        r.update(&a.id, |s| s.autostart = false).unwrap();
        r.update(&a.id, |s| s.folder = Some("Trabajo".into()))
            .unwrap();
        assert_eq!(r.get(&a.id).unwrap().folder.as_deref(), Some("Trabajo"));
        for bad in ["", " x", "a/b", "x\n"] {
            assert!(matches!(
                r.update(&a.id, |s| s.folder = Some(bad.into())),
                Err(RegistryError::BadFolder(_))
            ));
        }
        assert!(!r.get(&a.id).unwrap().autostart);
        r.remove(&a.id).unwrap();
        assert!(r.get(&a.id).is_none());
    }

    #[test]
    fn reorders_sessions_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let mut r = Registry::load(&path).unwrap();
        let ids: Vec<String> = ["a", "b", "c", "d"]
            .iter()
            .map(|n| {
                let mut s = session(n);
                s.folder = Some(if *n < "c" { "uno".into() } else { "dos".into() });
                r.add(s).unwrap().id
            })
            .collect();
        r.reorder(&[ids[2].clone(), ids[0].clone(), "no-existe".into()])
            .unwrap();
        r.set_folder_order(vec!["dos".into(), "uno".into(), "dos".into(), "a/b".into()])
            .unwrap();
        let back = Registry::load(&path).unwrap();
        let names: Vec<_> = back.sessions().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["c", "a", "b", "d"]);
        assert_eq!(back.folders(), ["dos", "uno"]);

        let mut back = back;
        assert_eq!(back.rename_folder("uno", "primera").unwrap(), 2);
        assert_eq!(back.folders(), ["dos", "primera"]);
        assert_eq!(back.rename_folder("dos", "").unwrap(), 2);
        assert_eq!(back.folders(), ["primera"]);
        assert!(
            back.sessions()
                .iter()
                .filter(|s| s.folder.is_none())
                .count()
                == 2
        );
    }

    #[test]
    fn a_failed_save_keeps_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let mut r = Registry::load(&path).unwrap();
        r.add(session("uno")).unwrap();
        // El temporal no se puede crear: el guardado falla y el fichero bueno sigue intacto.
        std::fs::create_dir(path.with_extension("json.tmp")).unwrap();
        assert!(r.add(session("dos")).is_err());
        let back = Registry::load(&path).unwrap();
        assert_eq!(back.sessions().len(), 1);
    }

    #[test]
    fn alerts_and_opened_by_roundtrip() {
        let mut s = session("a1");
        s.opened_by = Some("m1/b2".into());
        s.alerts.push(AlertRec {
            text: "listo".into(),
            at: 5,
            kind: None,
            item: None,
        });
        let back: Session = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.opened_by.as_deref(), Some("m1/b2"));
        assert_eq!(back.alerts[0].text, "listo");
        let plain = serde_json::to_string(&session("a2")).unwrap();
        assert!(!plain.contains("alerts") && !plain.contains("opened_by"));
    }

    #[test]
    fn notes_keep_their_kind_and_old_alerts_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Registry::load(&dir.path().join("s.json")).unwrap();
        let s = r.add(session("api")).unwrap();
        r.add_note(
            &s.id,
            "la orden",
            5,
            Some(NoteKind::Clipboard),
            Some("it1".into()),
        )
        .unwrap();
        r.add_alert(&s.id, "listo", 6).unwrap();
        let back = Registry::load(&dir.path().join("s.json")).unwrap();
        let a = &back.get(&s.id).unwrap().alerts;
        assert_eq!(a[0].kind, Some(NoteKind::Clipboard));
        assert_eq!(a[0].item.as_deref(), Some("it1"));
        assert_eq!((a[1].kind, a[1].item.as_deref()), (None, None));
        // Una alerta de antes (sin `kind`) se lee, y una de ahora se escribe sin él.
        let old: AlertRec = serde_json::from_str(r#"{"text":"x","at":1}"#).unwrap();
        assert_eq!(old.kind, None);
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"text":"x","at":1}"#
        );
        let json = serde_json::to_string(&a[0]).unwrap();
        assert!(json.contains(r#""kind":"clipboard""#), "{json}");
        // Quitado el envío, fuera su nota; las demás se quedan.
        assert!(r.drop_item_notes(&s.id, "it1").unwrap());
        assert!(!r.drop_item_notes(&s.id, "it1").unwrap());
        assert!(!r.drop_item_notes("no-existe", "it1").unwrap());
        let back = Registry::load(&dir.path().join("s.json")).unwrap();
        let a = &back.get(&s.id).unwrap().alerts;
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].text, "listo");
    }

    #[test]
    fn add_alert_keeps_the_last_ten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let mut r = Registry::load(&path).unwrap();
        let id = r.add(session("uno")).unwrap().id;
        for i in 1..=12 {
            r.add_alert(&id, &format!("aviso {i}"), i).unwrap();
        }
        let back = Registry::load(&path).unwrap();
        let alerts = &back.get(&id).unwrap().alerts;
        let at: Vec<u64> = alerts.iter().map(|a| a.at).collect();
        assert_eq!(at, (3..=12).collect::<Vec<_>>());
        assert_eq!(alerts[9].text, "aviso 12");
        assert!(matches!(
            r.add_alert("no-existe", "x", 1),
            Err(RegistryError::NotFound(_))
        ));
    }
}
