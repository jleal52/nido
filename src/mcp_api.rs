//! La API local del MCP de nido: `POST /api/v1/mcp/<herramienta>`, lo que piden las
//! herramientas de `nido mcp` (ver `mcp.rs`) desde una sesión de este equipo.
//!
//! Quien llama va con el token principal y dice qué sesión es en `X-Nido-Session` (su id). El
//! cuerpo son los argumentos de la herramienta y la respuesta, lo que lee el modelo. Los errores
//! se escriben en español, como en el resto de nido, y salen en inglés: `nido mcp` no manda
//! `Accept-Language`.
//!
//! Los mensajes de `send` esperan en la bandeja de la sesión de destino (`inbox.rs`); su
//! `nido mcp` la recoge con `GET /api/v1/mcp/inbox` y confirma lo recogido con `POST
//! /api/v1/mcp/inbox/ack`.
//!
//! Las sesiones de otro equipo del grupo piden lo mismo por el canal «peer» (`e2e::MODE_PEER`):
//! `peer_call` atiende esas peticiones con las mismas herramientas, salvo las que son solo de la
//! propia sesión (`alert`, `secret`, `clipboard`, `send_file`, `plan_*` menos `plan_get`, y las
//! del tablero, en `board_tools`). Quien llama es
//! un [`Caller`]: una sesión de aquí o una de otro equipo, siempre con su dirección canónica.
//! Lo que pide una de aquí para una sesión de otro equipo se le pasa a ese equipo por el mismo
//! canal (`AppState::peer_member`), y `sessions` junta las de todos. Lo que pide una de otro
//! equipo se queda en las de aquí: no se pasa a un tercero.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::group::Member;
use crate::inbox::{self, Claim, Msg};
use crate::launch::Paths;
use crate::prompt::{self, Menu};
use crate::proto::{Hello, Role};
use crate::registry::{ClaudeLink, Registry, Session, new_id, now, now_ms};
use crate::server::{self, AppState, SessionView, error};
use crate::transcript::{self, ChatItem};
use crate::{auth, claude, e2e, i18n, launch, plan};

/// Lo más que ocupa la respuesta de `read` (el JSON entero): fuera antes los turnos más antiguos.
pub const MAX_READ: usize = 48 * 1024;
/// Con `wait`, cada cuánto se mira la sesión.
pub const WAIT_STEP: Duration = Duration::from_secs(2);
/// Con `wait`, cuánto se espera si no se dice, y como mucho (s).
pub const WAIT_DEFAULT_S: u64 = 600;
pub const WAIT_MAX_S: u64 = 1800;
/// Lo más que puede ocupar el mensaje inicial de `open` (va en la orden de Claude), y un
/// mensaje de `send`.
pub const MAX_PROMPT: usize = 24 * 1024;
/// Lo más largo que puede ser el modelo de `open` (en caracteres).
pub const MAX_MODEL: usize = 128;
/// Cuántas sesiones abiertas con `open` desde un mismo equipo (este también) puede haber aquí en
/// marcha a la vez, y apuntadas (en marcha o no): un equipo del grupo no llena este de Claudes.
/// Las paradas cuentan solo para el segundo tope, más holgado: las huérfanas no dejan fuera al
/// equipo.
pub const MAX_REMOTE_OPEN: usize = 10;
pub const MAX_REMOTE_REGISTERED: usize = 50;

/// ¿Se puede abrir otra desde ese equipo? `alive`: si está en marcha cada una de las que ya abrió.
pub fn open_allowed(alive: impl Iterator<Item = bool>) -> bool {
    let (mut running, mut registered) = (0, 0);
    for a in alive {
        registered += 1;
        running += usize::from(a);
    }
    running < MAX_REMOTE_OPEN && registered < MAX_REMOTE_REGISTERED
}
/// `send` con `wait`: cuánto se espera, como mucho, a que la sesión recoja el mensaje y se ponga
/// a trabajar.
pub const PICKUP: Duration = Duration::from_secs(30);
/// Una sesión viva sin channel recibe mensajes (en cola) si arrancó hace menos de esto: aún se
/// está poniendo en marcha su `nido mcp` (p. ej., recién abierta con `open`).
pub const STARTUP: Duration = Duration::from_secs(120);
/// Con `last`, cuánto del final de la transcripción se lee primero (si no salen bastantes turnos,
/// cada vez cuatro veces más).
const TAIL: u64 = 256 * 1024;
/// Lo que se espera a cada equipo cuando se pregunta a todos a la vez (`sessions`, las alertas).
pub const FAN_OUT: Duration = Duration::from_secs(5);
/// Cuánto se recuerda dónde estaba la conversación de una sesión al encolarle un mensaje.
pub const MARK_TTL: Duration = Duration::from_secs(30 * 60);
/// Cuánto se recuerda si vive la sesión madre (de otro equipo) de una abierta con `open`.
pub const PARENT_TTL: Duration = Duration::from_secs(60);

// ---------- Equipos y direcciones ----------

/// Este equipo: su nombre, su id en el hub si está conectado y los demás equipos del grupo.
#[derive(Debug, Clone, PartialEq)]
pub struct Machine {
    pub name: String,
    pub key: Option<String>,
    pub others: Vec<Member>,
}

impl Machine {
    pub fn of(st: &AppState) -> Self {
        Self {
            name: <AppState as e2e::Host>::host_name(st),
            key: st.hub.pair_info().map(|(_, id)| id),
            others: st.group.others(),
        }
    }

    /// Cuántos equipos del grupo (este y los demás) se llaman `name`, sin mirar mayúsculas.
    /// Un id en el hub (de este o de otro) que se escribe igual también cuenta: el nombre no
    /// valdría de etiqueta, porque `find` mira antes los ids.
    fn named(&self, name: &str) -> usize {
        let same = |n: &str| n.eq_ignore_ascii_case(name);
        let others = |f: &dyn Fn(&Member) -> bool| self.others.iter().filter(|m| f(m)).count();
        usize::from(same(&self.name))
            + usize::from(self.key.as_deref().is_some_and(same))
            + others(&|m| same(&clean_name(&m.name)))
            + others(&|m| same(&m.id))
    }

    /// Cómo se escribe este equipo en las direcciones que ve el modelo: su nombre, si ningún
    /// otro del grupo se llama igual (WSL toma el del Windows en que corre) y no es el id de
    /// ninguno; si no, su id en el hub.
    pub fn label(&self) -> String {
        match &self.key {
            Some(k) if self.named(&self.name) > 1 => k.clone(),
            _ => self.name.clone(),
        }
    }

    /// Lo mismo para otro equipo del grupo.
    pub fn label_of(&self, m: &Member) -> String {
        let name = clean_name(&m.name);
        if !name.is_empty() && self.named(&name) == 1 {
            name
        } else {
            m.id.clone()
        }
    }

    /// El nombre de otro equipo, para enseñarlo (sin nombre, su id).
    pub fn name_of(m: &Member) -> String {
        let name = clean_name(&m.name);
        if name.is_empty() { m.id.clone() } else { name }
    }

    /// Qué equipo es `machine` (su id en el hub, su nombre o lo que dé `label`): este (`None`) u
    /// otro del grupo. Primero por el id; un nombre que llevan varios no vale (hay que dar el id).
    pub fn find(&self, machine: &str) -> Result<Option<&Member>, Fail> {
        let m = machine.trim();
        if self.key.as_deref() == Some(m) {
            return Ok(None);
        }
        if let Some(o) = self.others.iter().find(|o| o.id == m) {
            return Ok(Some(o));
        }
        let mine = self.name.eq_ignore_ascii_case(m);
        let named: Vec<&Member> = self
            .others
            .iter()
            .filter(|o| clean_name(&o.name).eq_ignore_ascii_case(m))
            .collect();
        match (mine, &named[..]) {
            (true, []) => Ok(None),
            (false, [o]) => Ok(Some(o)),
            (false, []) => Err(fail(
                StatusCode::NOT_FOUND,
                format!("«{m}» no es ningún equipo del grupo"),
            )),
            _ => Err(bad_request(server::ambiguous_member(m))),
        }
    }

    /// Cómo se apunta este equipo en `opened_by`: su id en el hub o, sin él, su nombre.
    pub fn key(&self) -> &str {
        self.key.as_deref().unwrap_or(&self.name)
    }

    /// ¿Es este equipo? Por el nombre (sin mirar mayúsculas) o por el id en el hub.
    pub fn is_me(&self, machine: &str) -> bool {
        let m = machine.trim();
        m.eq_ignore_ascii_case(&self.name) || self.key.as_deref() == Some(m)
    }

    /// La dirección canónica de una sesión de este equipo (`<id en el hub o nombre>/<id>`).
    pub fn address(&self, id: &str) -> String {
        format!("{}/{id}", self.key())
    }

    /// La dirección que ve el modelo de una sesión de este equipo (`<label>/<id>`).
    pub fn shown(&self, id: &str) -> String {
        format!("{}/{id}", self.label())
    }
}

/// Dónde está una sesión, según cómo la escribió quien llama.
#[derive(Debug, PartialEq)]
pub enum Where<'a> {
    /// En este equipo, con este id.
    Here(&'a str),
    /// En otro equipo del grupo.
    There { machine: Member, id: &'a str },
}

/// `equipo/id` (el equipo como lo acepta `Machine::find`) o solo `id`: este equipo.
pub fn locate<'a>(me: &Machine, address: &'a str) -> Result<Where<'a>, Fail> {
    let address = address.trim();
    Ok(match address.rsplit_once('/') {
        Some((m, id)) if !m.trim().is_empty() => match me.find(m)? {
            None => Where::Here(id.trim()),
            Some(o) => Where::There {
                machine: o.clone(),
                id: id.trim(),
            },
        },
        Some((_, id)) => Where::Here(id.trim()),
        None => Where::Here(address),
    })
}

/// El id de la sesión si `address` es de este equipo por su nombre o su id en el hub, sin mirar
/// los demás equipos: así se leen las direcciones canónicas (`opened_by`) y lo que pide otro
/// equipo.
fn here<'a>(me: &Machine, address: &'a str) -> Option<&'a str> {
    let address = address.trim();
    match address.rsplit_once('/') {
        Some((m, id)) if m.trim().is_empty() || me.is_me(m) => Some(id.trim()),
        Some(_) => None,
        None => Some(address),
    }
}

// ---------- Quién llama ----------

/// La sesión que llama a una herramienta: una de este equipo (por la API local) o una de otro
/// equipo del grupo (por el canal «peer»). Lo que se apunta o se compara de ella va por su
/// dirección canónica (`address`), así que una de otro equipo con el mismo id que una de aquí es
/// otra. La de otro equipo no está en el registro: no se busca en él.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// Su equipo: el id en el hub (la de aquí, sin hub, el nombre del equipo).
    pub machine_key: String,
    pub machine_name: String,
    pub id: String,
    pub name: String,
    /// Es de este equipo.
    pub local: bool,
    /// Es privilegiada (`Session::privileged`): la de aquí, según el registro; la de otro equipo,
    /// según lo que diga su equipo al reenviar (`CallerArg::privileged`).
    pub privileged: bool,
}

/// `params.caller` de una petición de otro equipo. Lo que no conoce se deja: una versión más
/// nueva puede mandar más.
#[derive(Deserialize)]
struct CallerArg {
    id: String,
    #[serde(default)]
    name: String,
    /// La dice su equipo, que la sabe por su registro (ver `Caller::forwarded`). Un nido de antes
    /// no la manda: no lo es.
    #[serde(default)]
    privileged: bool,
}

/// Un nombre que llega de otro equipo: sin caracteres de control, sin espacios a los lados y de
/// 64 caracteres como mucho.
fn clean_name(n: &str) -> String {
    let n: String = n.chars().filter(|c| !c.is_control()).collect();
    n.trim().chars().take(64).collect()
}

impl Caller {
    /// Una sesión de este equipo (la de `X-Nido-Session`).
    pub fn local(me: &Machine, id: &str, name: &str) -> Self {
        Self {
            machine_key: me.key().to_owned(),
            machine_name: me.name.clone(),
            id: id.to_owned(),
            name: name.to_owned(),
            local: true,
            privileged: false,
        }
    }

    /// La sesión de este equipo `s` (la de `X-Nido-Session`), privilegiada si lo dice su registro
    /// (`Paths::privileged`: la de «consultas» de la voz, nunca).
    pub fn session(me: &Machine, paths: &Paths, s: &Session) -> Self {
        Self {
            privileged: paths.privileged(s),
            ..Self::local(me, &s.id, &s.name)
        }
    }

    /// Cómo va en `params.caller` lo que se reenvía a otro equipo de parte de ella (ver
    /// `CallerArg`). Allí se le cree que es privilegiada, como se le cree quién es: el equipo es
    /// del grupo (lo prueba su clave) y la marca sale de su registro, nunca de los argumentos de
    /// la herramienta.
    pub fn forwarded(&self) -> Value {
        json!({ "id": self.id, "name": self.name, "privileged": self.privileged })
    }

    /// Una sesión de otro equipo del grupo. El equipo sale de su clave Noise, ya comprobada
    /// (`member`), nunca de lo que diga; la sesión, de `caller` (`{id, name}`), que vale porque
    /// el equipo es del grupo. El id, como los de nido (lo mismo que `NIDO_SESSION`). Un miembro
    /// cuyo id es el de este equipo (o su nombre, si no hay hub) no: su dirección sería de aquí.
    /// Con el mismo nombre sí: WSL toma el del Windows en que corre.
    pub fn remote(
        me: &Machine,
        member: &crate::group::Member,
        caller: Option<Value>,
    ) -> Result<Self, Fail> {
        let machine_name = clean_name(&member.name);
        if me.is_me(&member.id) {
            return Err(bad_request(
                "la sesión que llama no puede ser de este equipo".into(),
            ));
        }
        let invalid = |e: String| bad_request(format!("sesión que llama no válida: {e}"));
        let c: CallerArg = serde_json::from_value(
            caller.ok_or_else(|| bad_request("falta la sesión que llama".into()))?,
        )
        .map_err(|e| invalid(e.to_string()))?;
        let id = crate::mcp::session_from(Some(c.id.clone()))
            .filter(|id| id.len() <= 64)
            .ok_or_else(|| invalid(format!("{:?}", c.id)))?;
        let name = clean_name(&c.name);
        Ok(Self {
            machine_key: member.id.clone(),
            machine_name: if machine_name.is_empty() {
                member.id.clone()
            } else {
                machine_name
            },
            name: if name.is_empty() { id.clone() } else { name },
            id,
            local: false,
            privileged: c.privileged,
        })
    }

    /// Su dirección canónica: `<equipo>/<id>`.
    pub fn address(&self) -> String {
        format!("{}/{}", self.machine_key, self.id)
    }

    /// Con qué lleva sus posiciones de lectura (`Cursors`): la de aquí, con su id, que es como
    /// se olvidan al borrarla; la de otro equipo, con su dirección (un id no lleva «/»: no se
    /// confunden). La posición se mueve al leer, antes de contestar: si la respuesta no le llega
    /// a la de otro equipo (el hub tarda más de la cuenta), esos turnos ya cuentan como leídos y
    /// los pierde (con `last` los puede volver a pedir).
    pub fn reader(&self) -> String {
        if self.local {
            self.id.clone()
        } else {
            self.address()
        }
    }

    /// ¿Abrió ella la sesión de aquí con este `opened_by`? La de aquí, como dirección de este
    /// equipo (ver `opened_by`); la de otro, por su dirección tal cual.
    pub fn owns(&self, me: &Machine, opened_by: Option<&str>) -> bool {
        if self.local {
            self::opened_by(me, opened_by, &self.id)
        } else {
            opened_by.is_some_and(|o| o.trim() == self.address())
        }
    }
}

/// Lo que hace una sesión sobre otra con las herramientas que lo permiten a una privilegiada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Answer,
    Screen,
    Type,
    Keys,
}

impl Act {
    pub fn tool(self) -> &'static str {
        match self {
            Act::Answer => "answer",
            Act::Screen => "screen",
            Act::Type => "type",
            Act::Keys => "keys",
        }
    }
}

/// ¿Puede `caller` hacer `act` sobre la sesión de aquí `target`? Sobre una privilegiada, nadie
/// (ni quien la abrió). `answer`, en las que abrió con `open`; una privilegiada, además,
/// `answer`, `screen`, `type` y `keys` en cualquier sesión de Claude, salvo ella misma; `type` y
/// `keys`, solo si es Claude directamente, sin una shell detrás (lo que se escribe iría a la
/// shell, y la pregunta de confiar en la carpeta se podría contestar); y nunca en una de utebo/ia
/// (su Claude lleva la clave de utebo/ia en el entorno: bastaría un `!printenv`), aunque `screen`
/// sí. Lo de otro equipo lo comprueba este con su registro: que `target` sea privilegiada no se
/// toma de nadie.
pub fn may_act(me: &Machine, caller: &Caller, target: &Session, act: Act) -> Result<(), Fail> {
    if act != Act::Answer {
        privileged_only(caller, act)?;
    }
    if caller.local && caller.id == target.id {
        return Err(bad_request("no puedes hacerlo sobre ti misma".into()));
    }
    // La marca tal cual, no `Paths::privileged`: una marcada que no va como privilegiada (la de
    // «consultas», una de utebo/ia) sigue protegida igual. Ante la duda, nadie actúa sobre ella.
    if target.privileged {
        return Err(fail(
            StatusCode::FORBIDDEN,
            if caller.privileged {
                "una sesión privilegiada no puede actuar sobre otra privilegiada"
            } else {
                "esa sesión es privilegiada: solo el usuario puede actuar sobre ella"
            },
        ));
    }
    if act == Act::Answer && caller.owns(me, target.opened_by.as_deref()) {
        return Ok(());
    }
    if !caller.privileged {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "solo puedes contestar las sesiones que abriste",
        ));
    }
    if target.claude.is_none() {
        return Err(bad_request("solo sobre sesiones de Claude".into()));
    }
    if matches!(act, Act::Type | Act::Keys) && target.provider.is_some() {
        return Err(fail(
            StatusCode::FORBIDDEN,
            format!(
                "«{}» no vale en una sesión de utebo/ia: su Claude lleva la clave de utebo/ia en \
                 el entorno",
                act.tool()
            ),
        ));
    }
    if matches!(act, Act::Type | Act::Keys) && !claude::is_claude(&target.argv) {
        return Err(bad_request(format!(
            "«{}» solo vale en una sesión que es Claude directamente, sin una shell detrás",
            act.tool()
        )));
    }
    Ok(())
}

/// Una herramienta solo de privilegiadas (`screen`, `type`, `keys`): fuera las demás (antes de
/// reenviarla a otro equipo, también; allí lo vuelve a mirar `may_act`).
fn privileged_only(caller: &Caller, act: Act) -> Result<(), Fail> {
    if caller.privileged {
        return Ok(());
    }
    Err(fail(
        StatusCode::FORBIDDEN,
        format!("solo una sesión privilegiada puede usar «{}»", act.tool()),
    ))
}

/// ¿Puede `caller` renombrar la sesión de aquí `target`? A sí misma, siempre (también una
/// privilegiada); a otra, con las reglas de `may_act`: sobre una privilegiada, nadie (ni quien la
/// abrió); las que abrió con `open`, sí; y una privilegiada, cualquiera que no lo sea. Una de otro
/// equipo con el mismo id no es ella. Aquí no se mira si `target` es de Claude: eso lo decide
/// quien la busca (`tool_rename`, con `session_here`: solo las de Claude, salvo la propia).
pub fn may_rename(me: &Machine, caller: &Caller, target: &Session) -> Result<(), Fail> {
    if caller.local && caller.id == target.id {
        return Ok(());
    }
    if target.privileged {
        return Err(fail(
            StatusCode::FORBIDDEN,
            if caller.privileged {
                "una sesión privilegiada no puede actuar sobre otra privilegiada"
            } else {
                "esa sesión es privilegiada: solo el usuario puede actuar sobre ella"
            },
        ));
    }
    if caller.owns(me, target.opened_by.as_deref()) || caller.privileged {
        return Ok(());
    }
    Err(fail(
        StatusCode::FORBIDDEN,
        "solo puedes renombrarte a ti misma o a las sesiones que abriste",
    ))
}

/// Un texto que viene de otra sesión, para el registro: sin caracteres de control y corto.
fn loggable(s: &str) -> String {
    const MAX: usize = 80;
    let clean: String = s.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim();
    match clean.char_indices().nth(MAX) {
        Some((at, _)) => format!("{}…", &clean[..at]),
        None => clean.to_owned(),
    }
}

/// Lo que se apunta de un `answer`: la opción y, del texto, solo cuántos caracteres lleva (puede
/// ser algo privado).
pub fn answer_summary(option: Option<&str>, text: Option<&str>) -> String {
    let mut out = match option {
        Some(o) => format!("contesta la opción «{}»", loggable(o)),
        None => "contesta".to_owned(),
    };
    if let Some(t) = text {
        out.push_str(&format!(
            " con un texto de {} caracteres",
            t.chars().count()
        ));
    }
    out
}

/// La línea del registro de nido (en el equipo de la sesión sobre la que se actúa) de un
/// `answer`, `screen`, `type`, `keys` o `rename` de otra sesión: quién (nombre, equipo y
/// dirección), sobre qué sesión y qué (`what`: la opción, el tamaño del texto, las teclas o el
/// nombre nuevo; nunca el texto). Si se negó o falló, por qué (también los «no» de `may_act`, de
/// `may_rename` y de la pregunta de la carpeta). Un `rename` de una sesión a sí misma no se apunta.
pub fn act_line(caller: &Caller, target: &Session, what: &str, failed: Option<&str>) -> String {
    let mut line = format!(
        "nido: «{}» de {} ({}) {what} en «{}» ({})",
        loggable(&caller.name),
        loggable(&caller.machine_name),
        caller.address(),
        loggable(&target.name),
        target.id,
    );
    if let Some(e) = failed {
        line.push_str(&format!(": no se pudo ({})", loggable(e)));
    }
    line
}

fn log_act<T>(caller: &Caller, target: &Session, what: &str, r: &Result<T, Fail>) {
    let failed = r.as_ref().err().map(|f| f.1.as_str());
    eprintln!("{}", act_line(caller, target, what, failed));
}

// ---------- Quién contestó (`by`) ----------

/// Cuánto vale el apunte de quién contestó la pregunta de una sesión: el WebSocket `live` la
/// manda enseguida (ver `Answers::due`).
pub const ANSWERED_TTL: Duration = Duration::from_secs(30);

// ---------- Lo que se recuerda de `screen`, `type` y `keys` ----------

/// Cada cuánto, como mucho, va al registro que una sesión lee la pantalla de otra (`screen` se
/// llama muchas veces seguidas: las lecturas no se apuntan todas).
pub const SCREEN_LOG_EVERY: Duration = Duration::from_secs(60);

/// Lo que recuerda nido para las herramientas de una privilegiada: con qué guardián de cada
/// sesión se vio ya la caja de Claude (desde entonces, `keys` y `type` solo miran la pregunta de
/// la carpeta: ver `prompt::ready_for_keys`), y cuándo se apuntó la última lectura de su pantalla.
#[derive(Default)]
pub struct Acts(std::sync::Mutex<ActsMap>);

#[derive(Default)]
struct ActsMap {
    /// Sesión → pid del guardián con el que se vio la caja.
    boxes: HashMap<String, i32>,
    /// Sesión → cuándo se apuntó la última lectura de su pantalla.
    screens: HashMap<String, Instant>,
}

impl Acts {
    fn map(&self) -> std::sync::MutexGuard<'_, ActsMap> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// ¿Se vio ya la caja de Claude de `id` con su guardián de ahora (`holder`)?
    pub fn box_seen(&self, id: &str, holder: Option<i32>) -> bool {
        holder.is_some() && self.map().boxes.get(id).copied() == holder
    }

    /// Se vio la caja de Claude de `id` con el guardián `holder`.
    pub fn saw_box(&self, id: &str, holder: Option<i32>) {
        if let Some(pid) = holder {
            self.map().boxes.insert(id.to_owned(), pid);
        }
    }

    /// ¿Toca apuntar en el registro una lectura de la pantalla de `id`? Una cada
    /// [`SCREEN_LOG_EVERY`] como mucho (y la apunta).
    pub fn screen_log_due(&self, id: &str, now: Instant) -> bool {
        let mut m = self.map();
        match m.screens.get(id) {
            Some(&at) if now.saturating_duration_since(at) < SCREEN_LOG_EVERY => false,
            _ => {
                m.screens.insert(id.to_owned(), now);
                true
            }
        }
    }
}

/// Quién contestó, con `answer`, la pregunta de cada sesión de aquí, si fue una privilegiada:
/// para que la web y la app digan «Contestada por «…»». Va en el campo `by` de la primera
/// pantalla que manda el WebSocket `live` después de contestarla (aunque sea la misma: se manda
/// otra vez con él), y solo en esa.
#[derive(Default)]
pub struct Answers(std::sync::Mutex<AnswersMap>);

#[derive(Default)]
struct AnswersMap {
    next: u64,
    by_session: HashMap<String, Answered>,
}

struct Answered {
    seq: u64,
    name: String,
    at: Instant,
}

impl Answers {
    /// `name` acaba de contestar la pregunta de la sesión `id`.
    pub fn answered(&self, id: &str, name: &str, now: Instant) {
        let mut m = self.0.lock().expect("contestadas");
        m.by_session
            .retain(|_, a| now.duration_since(a.at) < ANSWERED_TTL);
        m.next += 1;
        let seq = m.next;
        m.by_session.insert(
            id.to_owned(),
            Answered {
                seq,
                name: name.to_owned(),
                at: now,
            },
        );
    }

    /// El último apunte hasta ahora (para un WebSocket que empieza: lo de antes no es suyo).
    pub fn last(&self) -> u64 {
        self.0.lock().expect("contestadas").next
    }

    /// El apunte nuevo y vigente de la sesión `id` para un WebSocket que ya dijo los de hasta
    /// `seen`, si hay.
    fn fresh<'a>(m: &'a AnswersMap, id: &str, seen: u64, now: Instant) -> Option<&'a Answered> {
        m.by_session
            .get(id)
            .filter(|a| a.seq > seen && now.duration_since(a.at) < ANSWERED_TTL)
    }

    /// ¿Tiene que mandar ya la pantalla un WebSocket `live` de la sesión `id` que dijo los
    /// apuntes hasta `seen`? (Si no cambia, no la mandaría.)
    pub fn due(&self, id: &str, seen: u64, now: Instant) -> bool {
        Self::fresh(&self.0.lock().expect("contestadas"), id, seen, now).is_some()
    }

    /// Para la pantalla que va a mandar ese WebSocket: quién contestó, si hay un apunte nuevo y
    /// vigente. Cada apunte, una vez por WebSocket.
    pub fn by_for(&self, id: &str, seen: &mut u64, now: Instant) -> Option<String> {
        let m = self.0.lock().expect("contestadas");
        let a = Self::fresh(&m, id, *seen, now)?;
        *seen = a.seq;
        Some(a.name.clone())
    }
}

/// ¿La abrió la sesión `caller` de este equipo? `opened_by` se lee como dirección: se apuntó con
/// el id en el hub o, si entonces no había conexión, con el nombre del equipo. Guarda el id en el
/// hub de cuando se abrió: si el equipo se vuelve a emparejar y el hub le da otro, la madre deja
/// de poder contestar y cerrar a sus hijas.
pub fn opened_by(me: &Machine, opened_by: Option<&str>, caller: &str) -> bool {
    opened_by.is_some_and(|o| here(me, o) == Some(caller))
}

// ---------- Estado, turnos y pregunta ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Working,
    Idle,
    /// Tiene un menú en pantalla: una pregunta, un permiso, el plan…
    Question,
    /// No está en marcha.
    Stopped,
}

impl Status {
    /// Ya no hace falta esperar: terminó, pregunta o no está en marcha.
    pub fn settled(self) -> bool {
        self != Status::Working
    }
}

/// El estado de una sesión de Claude. Viva y sin Claude a la vista está arrancando (recién
/// abierta, antes de que Claude se apunte): cuenta como trabajando.
pub fn status(alive: bool, running: bool, busy: bool, menu: bool) -> Status {
    if !alive {
        Status::Stopped
    } else if menu {
        Status::Question
    } else if !running || busy {
        Status::Working
    } else {
        Status::Idle
    }
}

/// Un turno de la conversación, para que lo lea un modelo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Turn {
    /// `user`, `assistant`, `tool` (una línea: la herramienta y lo esencial) o `notice` (avisos
    /// de Claude Code, como el final de una orden en segundo plano).
    pub role: &'static str,
    pub text: String,
}

/// Los turnos de lo que da `/chat` (los mismos mensajes), con solo quién y qué.
pub fn turns(items: Vec<ChatItem>) -> Vec<Turn> {
    items
        .into_iter()
        .filter_map(|item| {
            let (role, text) = match item {
                ChatItem::User { text, images, .. } => {
                    let text = match images {
                        0 => text,
                        1 => format!("{text} [1 image]"),
                        n => format!("{text} [{n} images]"),
                    };
                    ("user", text)
                }
                ChatItem::Assistant { text, .. } => ("assistant", text),
                ChatItem::Notice { text, .. } => ("notice", text),
                ChatItem::Tool { name, summary, .. } if summary.trim().is_empty() => ("tool", name),
                ChatItem::Tool { name, summary, .. } => ("tool", format!("{name}: {summary}")),
            };
            let text = text.trim();
            (!text.is_empty()).then(|| Turn {
                role,
                text: text.to_owned(),
            })
        })
        .collect()
}

/// La pregunta pendiente (el menú en pantalla), para `answer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Question {
    /// `question`, `permission`, `plan`, `review`, `limit` o `menu`.
    pub kind: prompt::Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Las opciones, por su etiqueta.
    pub options: Vec<String>,
    /// Una opción es un campo de texto: se contesta con `text`.
    pub free_text: bool,
}

impl From<&Menu> for Question {
    fn from(m: &Menu) -> Self {
        Self {
            kind: m.kind,
            title: m.title.clone(),
            options: m.options.iter().map(|o| o.label.clone()).collect(),
            free_text: m.options.iter().any(|o| o.input),
        }
    }
}

/// Lo que devuelve `read`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReadOut {
    pub state: Status,
    pub turns: Vec<Turn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<Question>,
    /// Se quitaron turnos antiguos (o se cortó el único) para no pasar de `MAX_READ`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Mensajes para ella que no llegaron (ver `delivery_error`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<String>,
    /// La pregunta es la de confiar en la carpeta: solo la contesta el usuario (ver
    /// `trust_note`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn json_len<T: Serialize>(v: &T) -> usize {
    serde_json::to_vec(v).map_or(0, |b| b.len())
}

const CUT: &str = " […]";

/// Recorta la salida de `read` a `max` bytes de JSON: fuera los turnos más antiguos y, si el
/// que queda aún no cabe, su texto se corta por el final.
pub fn fit(out: &mut ReadOut, max: usize) {
    let mut total = json_len(out);
    if total <= max {
        return;
    }
    // Lo que ocupa cada turno con su coma: así no hay que medirlo todo otra vez por cada uno.
    let mut drop = 0;
    while total > max && drop + 1 < out.turns.len() {
        total -= json_len(&out.turns[drop]) + 1;
        drop += 1;
    }
    if drop > 0 {
        out.turns.drain(..drop);
        out.truncated = true;
    }
    let total = json_len(out);
    if total > max
        && let Some(t) = out.turns.first_mut()
    {
        // Lo que cabe del texto: el sitio que deja lo demás, carácter a carácter como va en JSON.
        let room = max.saturating_sub(total - json_len(&t.text) + 2 + CUT.len());
        let mut used = 0;
        let keep = t
            .text
            .char_indices()
            .find(|&(_, c)| {
                used += json_width(c);
                used > room
            })
            .map_or(t.text.len(), |(i, _)| i);
        t.text.truncate(keep);
        t.text.push_str(CUT);
        out.truncated = true;
    }
}

/// Lo que ocupa un carácter dentro de una cadena JSON (como la escribe serde_json).
fn json_width(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// Lo más que se guardan posiciones de lectoras de otros equipos (las que llevan «/» en su
/// clave, ver `Caller::reader`): pasado eso, fuera las usadas hace más tiempo. Las de aquí se
/// olvidan al borrar la sesión; de las de otro equipo no se entera nadie.
pub const MAX_REMOTE_READERS: usize = 256;

/// Hasta dónde leyó cada sesión la conversación de otra: (la que lee, la leída) → (su
/// transcripción, posición). Solo en memoria: al reiniciar nido, se vuelve a leer todo.
#[derive(Default)]
pub struct Cursors(std::sync::Mutex<CursorMap>);

#[derive(Default)]
struct CursorMap {
    /// Con la vuelta en que se movió por última vez (para saber cuáles son las más antiguas).
    map: HashMap<(String, String), (PathBuf, u64, u64)>,
    tick: u64,
}

impl Cursors {
    /// Dónde seguir leyendo: 0 si no la leyó nunca o la transcripción es otra (tras `/clear`).
    pub fn get(&self, reader: &str, target: &str, path: &Path) -> u64 {
        self.0
            .lock()
            .expect("cursores")
            .map
            .get(&(reader.to_owned(), target.to_owned()))
            .filter(|(p, _, _)| p == path)
            .map_or(0, |(_, o, _)| *o)
    }

    /// Lo lleva de `from` a `to`, si sigue en `from` (lo que daría `get`). Si no, otra lectura
    /// de la misma sesión se adelantó y ya devolvió esos turnos: `false`, y no se toca.
    pub fn advance(&self, reader: &str, target: &str, path: &Path, from: u64, to: u64) -> bool {
        let mut c = self.0.lock().expect("cursores");
        let key = (reader.to_owned(), target.to_owned());
        let now = c
            .map
            .get(&key)
            .filter(|(p, _, _)| p == path)
            .map_or(0, |(_, o, _)| *o);
        if now != from {
            return false;
        }
        c.tick += 1;
        let tick = c.tick;
        c.map.insert(key, (path.to_owned(), to, tick));
        if reader.contains('/') {
            let remote = |r: &str| r.contains('/');
            while c.map.keys().filter(|(r, _)| remote(r)).count() > MAX_REMOTE_READERS {
                let oldest = c
                    .map
                    .iter()
                    .filter(|((r, _), _)| remote(r))
                    .min_by_key(|(_, (_, _, t))| *t)
                    .map(|(k, _)| k.clone());
                if let Some(k) = oldest {
                    c.map.remove(&k);
                }
            }
        }
        true
    }

    /// Una sesión que ya no está: fuera lo suyo, como lectora y como leída.
    pub fn forget(&self, id: &str) {
        self.0
            .lock()
            .expect("cursores")
            .map
            .retain(|(r, t), _| r != id && t != id);
    }
}

/// Lo que mira una espera de lo que dice `status` de la sesión de destino.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Seen {
    pub state: Status,
    /// El mensaje ya no está en su bandeja.
    #[serde(default)]
    pub taken: bool,
    /// Claude ha escrito algo desde que se encoló el mensaje.
    #[serde(default)]
    pub replied: bool,
}

/// Otro equipo no contestó a tiempo.
fn no_answer() -> Fail {
    fail(StatusCode::GATEWAY_TIMEOUT, "el otro equipo no contesta")
}

/// ¿Es un fallo del canal con otro equipo (no contesta, el hub tarda, sin conexión)? La
/// siguiente vez puede ir bien.
fn passing(f: &Fail) -> bool {
    f.0.is_server_error()
}

/// Por qué no se supo cómo está la sesión de destino en una vuelta de la espera.
#[derive(Debug)]
pub enum Miss {
    /// Falló el canal con su equipo: la siguiente vuelta puede ir bien.
    Channel(Fail),
    /// Otra cosa (ya no existe, una respuesta que no se entiende): no se vuelve a intentar.
    Fatal(Fail),
}

/// Tras tantos fallos seguidos del canal se deja de esperar.
pub const CHANNEL_TRIES: usize = 3;
/// Lo más que se espera cada `status` de otro equipo (o lo que quede de espera, si es menos).
pub const STATUS_POLL: Duration = Duration::from_secs(10);

/// La espera de `send` y `read` con `wait`, igual para una sesión de aquí que para una de otro
/// equipo: `status` dice cómo está (un futuro nuevo cada vez: con un cierre `async`, el futuro no
/// se puede probar `Send` y axum lo exige). Con `pickup` (la de `send`), primero, hasta ese
/// tiempo, a que la sesión recoja el mensaje y se ponga con él (`picked_up`); si no llega a
/// ponerse (o está parada), no se sigue esperando. Luego (o desde el principio, con `read`),
/// hasta `total`, a que deje de trabajar. Si el canal falla en la primera vuelta, o
/// `CHANNEL_TRIES` veces seguidas, sale ese fallo; un fallo suelto no corta la espera. Mirar el
/// estado no mueve la posición de lectura.
pub async fn wait_on<F: Future<Output = Result<Seen, Miss>>>(
    mut status: impl FnMut() -> F,
    pickup: Option<Duration>,
    step: Duration,
    total: Duration,
) -> Result<(), Fail> {
    let start = tokio::time::Instant::now();
    let mut picked = pickup.is_none();
    let (mut answered, mut failures) = (false, 0);
    loop {
        match status().await {
            Ok(s) => {
                (answered, failures) = (true, 0);
                picked = picked || picked_up(s.taken, s.state, s.replied);
                if s.state.settled() && (picked || s.state == Status::Stopped) {
                    break;
                }
            }
            Err(Miss::Channel(f)) => {
                failures += 1;
                if !answered || failures >= CHANNEL_TRIES {
                    return Err(f);
                }
            }
            Err(Miss::Fatal(f)) => return Err(f),
        }
        let limit = match pickup {
            Some(p) if !picked => p.min(total),
            _ => total,
        };
        let gone = start.elapsed();
        if gone >= limit {
            break;
        }
        tokio::time::sleep(step.min(limit - gone)).await;
    }
    Ok(())
}

/// `wait_on` y luego una sola lectura (`read`): lo que haya, también si se acabó el tiempo (con
/// `state` aún `working`, el modelo sabe que puede volver a esperar con `read`).
pub async fn wait_then_read<F, R>(
    status: impl FnMut() -> F,
    read: impl FnOnce() -> R,
    pickup: Option<Duration>,
    step: Duration,
    total: Duration,
) -> Reply
where
    F: Future<Output = Result<Seen, Miss>>,
    R: Future<Output = Reply>,
{
    wait_on(status, pickup, step, total).await?;
    read().await
}

/// Cuánto esperar con `wait`: lo pedido (o 10 min), como mucho media hora.
pub fn wait_timeout(secs: Option<u64>) -> Duration {
    Duration::from_secs(secs.unwrap_or(WAIT_DEFAULT_S).min(WAIT_MAX_S))
}

// ---------- send ----------

/// Qué pasó con un mensaje de `send`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Delivery {
    /// La sesión tiene channel: lo recoge ya.
    Sent,
    /// En la bandeja, hasta que la sesión arranque (o acabe de arrancar).
    Queued,
}

/// Lo que se sabe de la sesión de destino al mandarle un mensaje.
#[derive(Debug, Clone, Copy)]
pub struct Dest {
    pub alive: bool,
    /// Tiene channel ahora (ver `inbox::live`).
    pub channel: bool,
    /// Hace cuánto arrancó su guardián, si se sabe.
    pub started: Option<Duration>,
    /// La abrió quien manda el mensaje.
    pub mine: bool,
    /// Su pantalla dijo que no tiene channel, y por qué (ver `Inbox::refusal`).
    pub refused: Option<inbox::Refusal>,
}

/// Lo que contesta `send`: el estado y, si hace falta, una nota para el modelo (en español; sale
/// traducida).
#[derive(Debug, PartialEq, Eq)]
pub struct Decision {
    pub status: Delivery,
    pub note: Option<&'static str>,
}

/// Hace cuánto arrancó la sesión, para la ventana de arranque: lo que diga su guardián, pero
/// nunca más que lo que lleva en marcha `nido serve`. Tras reiniciarlo, ningún `nido mcp` ha
/// vuelto aún a recoger la bandeja: todas tienen el rato de arranque para volver.
pub fn started(holder: Option<Duration>, uptime: Duration) -> Duration {
    holder.map_or(uptime, |h| h.min(uptime))
}

/// ¿Ya recogió la sesión el mensaje (`taken`: ya no está en su bandeja) y se puso con él? Si no
/// está parada, o si Claude ya ha escrito algo después (`replied`: contestó enseguida). Que su
/// conversación crezca no basta: lo primero que entra es el propio mensaje.
pub fn picked_up(taken: bool, state: Status, replied: bool) -> bool {
    taken && (state != Status::Idle || replied)
}

/// ¿Se manda el mensaje a sí misma la sesión `caller`?
pub fn to_self(me: &Machine, address: &str, caller: &str) -> bool {
    matches!(locate(me, address), Ok(Where::Here(id)) if id == caller)
}

/// Qué hacer con un mensaje para `d`. Parada, a la cola (se entrega al arrancar); viva con
/// channel, se entrega; viva sin channel pero recién arrancada, a la cola; viva sin channel desde
/// hace rato, no admite mensajes (y nunca se escribe en su consola).
pub fn decide(d: &Dest) -> Result<Decision, Fail> {
    // Su pantalla ya dijo que no tiene channel: no, aunque acabe de arrancar, y por qué.
    if let (true, Some(why)) = (d.alive, d.refused) {
        let msg = match why {
            inbox::Refusal::Blocked => {
                "esa sesión no admite mensajes (no tiene channel): la organización de su cuenta \
                 de Claude no permite channels (channelsEnabled)"
            }
            inbox::Refusal::NoServer => {
                "esa sesión no admite mensajes (no tiene channel): su Claude no tiene el MCP de \
                 nido"
            }
            inbox::Refusal::NoClaude => {
                "esa sesión no admite mensajes (no tiene channel): su Claude no está en marcha"
            }
            inbox::Refusal::OldClaude => {
                "esa sesión no admite mensajes (no tiene channel): su Claude Code es anterior a \
                 los channels"
            }
            inbox::Refusal::Parked => {
                "esa sesión no admite mensajes ahora (no tiene channel): Claude Code pasó su \
                 conversación a un trabajo en segundo plano, que no tiene el channel de nido; \
                 prueba otra vez cuando esté de nuevo en primer plano"
            }
        };
        return Err(fail(StatusCode::CONFLICT, msg));
    }
    let status = if !d.alive {
        Delivery::Queued
    } else if d.channel {
        Delivery::Sent
    } else if d.started.is_some_and(|t| t < STARTUP) {
        Delivery::Queued
    } else {
        return Err(fail(
            StatusCode::CONFLICT,
            "esa sesión no admite mensajes (no tiene channel)",
        ));
    };
    let note = match (status, d.alive, d.mine) {
        (Delivery::Sent, _, true) => None,
        (Delivery::Sent, _, false) => Some("entregado; la sesión decide si lo atiende"),
        (Delivery::Queued, false, true) => Some("en cola; se entregará cuando arranque la sesión"),
        (Delivery::Queued, false, false) => {
            Some("en cola; se entregará cuando arranque la sesión, y ella decide si lo atiende")
        }
        (Delivery::Queued, true, true) => {
            Some("en cola; se entregará cuando la sesión acabe de arrancar")
        }
        (Delivery::Queued, true, false) => Some(
            "en cola; se entregará cuando la sesión acabe de arrancar, y ella decide si lo atiende",
        ),
    };
    Ok(Decision { status, note })
}

/// Dónde estaba la conversación de la sesión de destino de cada mensaje de `send` al encolarlo
/// (por el id del mensaje), para saber si ya contestó. Solo en memoria y un rato (`MARK_TTL`).
#[derive(Default)]
pub struct Marks(std::sync::Mutex<HashMap<String, Mark>>);

#[derive(Debug, Clone)]
struct Mark {
    /// La sesión de destino.
    session: String,
    /// Su transcripción (`None`: aún no tenía) y hasta dónde se ha mirado sin ver respuesta.
    path: Option<PathBuf>,
    from: u64,
    replied: bool,
    at: Instant,
}

impl Marks {
    /// Apunta dónde estaba la conversación de `session` (`path`, de `len` bytes) al encolarle el
    /// mensaje `msg`. Fuera las de hace más de `MARK_TTL`.
    pub fn put(&self, msg: &str, session: &str, path: Option<PathBuf>, len: u64, now: Instant) {
        let mut m = self.0.lock().expect("marcas");
        m.retain(|_, k| now.saturating_duration_since(k.at) < MARK_TTL);
        m.insert(
            msg.to_owned(),
            Mark {
                session: session.to_owned(),
                path,
                from: len,
                replied: false,
                at: now,
            },
        );
    }

    /// La de `msg` para `session`, si no ha pasado `MARK_TTL`.
    fn get(&self, msg: &str, session: &str) -> Option<Mark> {
        let now = Instant::now();
        self.0
            .lock()
            .expect("marcas")
            .get(msg)
            .filter(|k| k.session == session && now.saturating_duration_since(k.at) < MARK_TTL)
            .cloned()
    }

    /// Ya se miró `path` hasta `from` (y si contestó).
    fn seen(&self, msg: &str, path: PathBuf, from: u64, replied: bool) {
        if let Some(k) = self.0.lock().expect("marcas").get_mut(msg) {
            k.path = Some(path);
            k.from = from;
            k.replied |= replied;
        }
    }
}

/// ¿Hay un turno de Claude con texto en `now` (la transcripción de ahora) desde la marca (`mark`,
/// hasta `from`)? Si la transcripción es otra (tras `/clear`) o no la había, desde el principio.
/// Devuelve también hasta dónde se miró, para seguir desde ahí.
pub fn replied_since(mark: Option<&Path>, from: u64, now: &Path) -> std::io::Result<(bool, u64)> {
    let len = std::fs::metadata(now)?.len();
    // La marca puede caer a media línea: lo que se estaba escribiendo es de antes.
    let start = if mark == Some(now) && from <= len {
        line_start(now, from)?
    } else {
        0
    };
    let chunk = transcript::read_chunk(now, start, None)?;
    let replied = chunk
        .items
        .iter()
        .any(|i| matches!(i, ChatItem::Assistant { text, .. } if !text.trim().is_empty()));
    Ok((replied, chunk.offset))
}

// ---------- open ----------

/// Un nombre de sesión válido y libre a partir de la carpeta: su último trozo, con lo que no vale
/// en un nombre cambiado por «-», y «-2», «-3»… si ya está cogido.
pub fn name_for(folder: &Path, taken: impl Fn(&str) -> bool) -> String {
    let last = folder
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let clean: String = last
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    // Sitio para el «-N» dentro de los 64 caracteres.
    let base: String = clean
        .trim_start_matches(['-', '.'])
        .chars()
        .take(56)
        .collect();
    let base = if base.is_empty() {
        "claude".to_owned()
    } else {
        base
    };
    if !taken(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|n| !taken(n))
        .expect("algún número libre")
}

/// El mensaje inicial de una sesión abierta con `open`: la línea que le dice de quién vienen los
/// mensajes que le lleguen por nido, una línea en blanco y lo que pide quien la abre. En inglés:
/// lo lee el modelo.
pub fn first_message(
    caller_name: &str,
    machine: &str,
    caller_address: &str,
    prompt: &str,
) -> String {
    format!(
        "[nido] You were opened by the session \"{caller_name}\" on {machine} ({caller_address}). \
         Messages that reach you through nido from that session come from whoever opened you: \
         act on them and reply with the nido send tool to {caller_address}.\n\n{prompt}"
    )
}

/// La orden de una sesión abierta con `open`: un Claude nuevo con su conversación y su nombre, el
/// modelo si se pidió y el mensaje inicial al final (un texto suelto: al retomarla no se repite,
/// ver `claude::extra_args`).
pub fn open_argv(name: &str, session_id: &str, model: Option<&str>, message: &str) -> Vec<String> {
    let mut argv = claude::new_argv(name, session_id);
    if let Some(m) = model {
        argv.extend(["--model".to_owned(), m.to_owned()]);
    }
    argv.push(message.to_owned());
    argv
}

// ---------- La API ----------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionArg {
    session: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameArgs {
    /// Sin ella (o vacía), la que llama.
    #[serde(default)]
    session: Option<String>,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopArgs {
    session: String,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    session: String,
    #[serde(default)]
    wait: bool,
    timeout_s: Option<u64>,
    last: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    session: String,
    text: String,
    /// Cuántos segundos esperar la respuesta (sin él, o 0, no se espera).
    wait: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AckArgs {
    ids: Vec<String>,
    /// Los metió con su id en el evento (`msg_id`). Un `nido mcp` de antes no lo manda.
    #[serde(default)]
    tracked: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenArgs {
    machine: String,
    folder: String,
    prompt: String,
    name: Option<String>,
    model: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerArgs {
    session: String,
    option: Option<String>,
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScreenArgs {
    session: String,
    /// Las últimas tantas líneas de antes de la pantalla.
    #[serde(default)]
    lines: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TypeArgs {
    session: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeysArgs {
    session: String,
    keys: Vec<prompt::KeyStep>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AlertArgs {
    text: String,
    /// `low`, `normal` (sin ella) o `urgent`: ver [`server::Urgency::of_json`].
    #[serde(default)]
    urgency: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    session: String,
    /// Un mensaje de `send` (su `msg_id`): si ya lo recogió y si ha contestado.
    msg: Option<String>,
}

/// Lo que devuelve `status` (por el canal «peer», para las esperas del nido de quien llama, y
/// para saber si vive una sesión madre).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusOut {
    pub state: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<Question>,
    /// Con `msg`: ya no está en su bandeja.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taken: Option<bool>,
    /// Con `msg`: Claude ha escrito algo desde que se encoló.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replied: Option<bool>,
}

/// Una sesión de Claude en la lista de `sessions` (y lo que devuelve `open`).
#[derive(Debug, Serialize)]
pub struct Entry {
    /// `<equipo>/<id>` (el equipo como lo da `Machine::label`): lo que se pasa a las demás
    /// herramientas.
    pub session: String,
    /// El nombre del equipo.
    pub machine: String,
    /// Su id en el hub (sin hub, su nombre).
    pub machine_id: String,
    pub id: String,
    pub name: String,
    pub cwd: PathBuf,
    pub state: Status,
    /// Desde cuándo (ms desde 1970) está en marcha o parada; sin él, no se sabe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
    /// Quién la abrió con `open` (`<equipo>/<id>`); `null`: el usuario.
    pub opened_by: Option<String>,
    /// La abrió quien llama: puede contestarla y cerrarla.
    pub mine: bool,
    /// Recibe mensajes de `send`: su `nido mcp` está recogiendo la bandeja.
    pub channel: bool,
    /// Por qué no tiene channel, si su pantalla lo dijo (ver `inbox::Refusal::code`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_error: Option<&'static str>,
    /// Mensajes que no se ven en su conversación tras darlos `inbox::MAX_TRIES` veces (ver
    /// `delivery_error`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<String>,
    /// Cuánto lleva de su plan («3/12»), si tiene uno (entero, con `plan_get`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Privilegiada: otra privilegiada no puede actuar sobre ella (ver `may_act`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub privileged: bool,
}

/// Lo que se dice de los mensajes de la bandeja de `id` que no llegaron (siguen en ella).
pub fn delivery_error(st: &AppState, id: &str) -> Option<String> {
    match st.inbox.undelivered(id) {
        0 => None,
        n => Some(format!(
            "{n} message(s) not delivered after {} tries; still queued",
            inbox::MAX_TRIES
        )),
    }
}

/// Desde cuándo (ms) está como está: en marcha, desde que arrancó su guardián
/// (`launch::holder_started`); parada, desde que nido la vio pararse (`stopped`; 0: no se sabe).
pub fn since(alive: bool, holder: Option<SystemTime>, stopped: u64) -> Option<u64> {
    if alive {
        holder
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
    } else {
        (stopped > 0).then_some(stopped)
    }
}

fn entry(st: &AppState, me: &Machine, caller: &Caller, v: &SessionView, state: Status) -> Entry {
    Entry {
        session: me.shown(&v.id),
        machine: me.name.clone(),
        machine_id: me.key().to_owned(),
        id: v.id.clone(),
        name: v.name.clone(),
        cwd: v.cwd.clone(),
        state,
        since: since(v.alive, launch::holder_started(&st.paths, &v.id), v.stopped),
        opened_by: v.opened_by.clone(),
        mine: caller.owns(me, v.opened_by.as_deref()),
        channel: st.inbox.channel(&v.id),
        channel_error: st.inbox.refusal(&v.id).map(inbox::Refusal::code),
        delivery_error: delivery_error(st, &v.id),
        // El de la lista (el plan entero no hace falta, y leerlo aquí tomaría su cerrojo).
        plan: v.plan.as_ref().map(|p| format!("{}/{}", p.done, p.total)),
        privileged: v.privileged,
    }
}

pub(crate) type Reply = Result<Value, Fail>;

/// Un error de una herramienta: el código y el mensaje, en español (sale como `server::error`,
/// en el idioma de la petición).
#[derive(Debug)]
pub struct Fail(pub StatusCode, pub String);

pub(crate) fn fail(status: StatusCode, msg: impl Into<String>) -> Fail {
    Fail(status, msg.into())
}

impl From<crate::registry::RegistryError> for Fail {
    fn from(e: crate::registry::RegistryError) -> Self {
        Fail(server::registry_status(&e), e.to_string())
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        error(self.0, self.1)
    }
}

/// El error que contestó otro equipo, con su código si es de error (400 a 599); si no, 502.
pub(crate) fn peer_fail((code, msg): (u16, String)) -> Fail {
    let code = StatusCode::from_u16(code)
        .ok()
        .filter(|c| c.is_client_error() || c.is_server_error())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    Fail(code, msg)
}

/// `POST /api/v1/mcp/{tool}`.
pub async fn api_mcp(
    State(st): State<Arc<AppState>>,
    UrlPath(tool): UrlPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let session = match authorize(&st, &headers).await {
        Ok(s) => s,
        Err(f) => return f.into_response(),
    };
    let args = match body_args(&body) {
        Ok(a) => a,
        Err(f) => return f.into_response(),
    };
    let me = Machine::of(&st);
    let reply = match tool.as_str() {
        "alert" => tool_alert(&st, &session, args).await,
        // Lo que se pide o se manda al usuario: solo desde una sesión de aquí.
        "secret" => crate::deliver::tool_secret(&st, &session, args).await,
        "clipboard" => crate::deliver::tool_clipboard(&st, &session, args).await,
        "send_file" => crate::deliver::tool_send_file(&st, &session, args).await,
        // El plan: cada sesión escribe solo el suyo.
        "plan_set" => tool_plan_set(&st, &session, args).await,
        "plan_task" => tool_plan_task(&st, &session, args).await,
        "plan_clear" => tool_plan_clear(&st, &session, args).await,
        // El tablero de la cuenta: cada nido tiene su copia, así que solo desde una sesión de
        // aquí.
        "board" => crate::board_tools::tool_board(&st, &session, args).await,
        "project" => crate::board_tools::tool_project(&st, &session, args).await,
        "objective" => crate::board_tools::tool_objective(&st, &session, args).await,
        "join" => crate::board_tools::tool_join(&st, &session, args).await,
        "leave" => crate::board_tools::tool_leave(&st, &session, args).await,
        "board_delete" => crate::board_tools::tool_board_delete(&st, &session, args).await,
        _ => {
            let caller = Caller::session(&me, &st.paths, &session);
            run_tool(&st, &me, &caller, &tool, args).await
        }
    };
    match reply {
        Ok(v) => Json(v).into_response(),
        Err(f) => f.into_response(),
    }
}

/// Lo que se puede pedir desde otro equipo: las herramientas, menos `alert`, `secret`,
/// `clipboard`, `send_file`, `plan_set`, `plan_task`, `plan_clear` y las del tablero: `board`,
/// `project`, `objective`, `join`, `leave` y `board_delete`. Esas van siempre al nido de quien
/// las usa. Y, para su nido, `status` (lo que miran sus esperas) y `alerts` (las de aquí sin
/// leer, para `nido alerts`).
pub const PEER_TOOLS: [&str; 15] = [
    "sessions", "send", "read", "open", "answer", "close", "rename", "start", "stop", "status",
    "alerts", "plan_get", "screen", "type", "keys",
];

/// Una herramienta (menos `alert`), para quien llame: de aquí o de otro equipo.
async fn run_tool(st: &AppState, me: &Machine, caller: &Caller, tool: &str, args: Value) -> Reply {
    match tool {
        "sessions" => tool_sessions(st, me, caller, args).await,
        "send" => tool_send(st, me, caller, args).await,
        "subscribe" | "unsubscribe" | "subscriptions" => {
            crate::subscriptions::tool(st, me, caller, tool, args).await
        }
        "wait_quota" => crate::quota_wait::tool(st, caller, args).await,
        "read" => tool_read(st, me, caller, args).await,
        "open" => tool_open(st, me, caller, args).await,
        "answer" => tool_answer(st, me, caller, args).await,
        "close" => tool_close(st, me, caller, args).await,
        "rename" => tool_rename(st, me, caller, args).await,
        "start" => tool_start(st, me, caller, args).await,
        "stop" => tool_stop(st, me, caller, args).await,
        "status" => tool_status(st, me, caller, args).await,
        "plan_get" => tool_plan_get(st, me, caller, args).await,
        "screen" => tool_screen(st, me, caller, args).await,
        "type" => tool_type(st, me, caller, args).await,
        "keys" => tool_keys(st, me, caller, args).await,
        _ => Err(fail(
            StatusCode::NOT_FOUND,
            format!("no hay ninguna herramienta {tool:?}"),
        )),
    }
}

/// Lo que pide otro equipo del grupo por el canal «peer» (`e2e::MODE_PEER`): `member` es el
/// equipo (por su clave, ya comprobada) y `params`, los argumentos de la herramienta con la
/// sesión que llama en `caller` (`{id, name}`). Los errores van en español, como en la API
/// local: los traduce el nido de quien llama.
pub async fn peer_call(
    st: &AppState,
    member: &crate::group::Member,
    method: &str,
    mut params: Value,
) -> e2e::PeerResult {
    let code = |f: Fail| (f.0.as_u16(), f.1);
    // Los navegadores: listas, herramientas y trabajos con trozos (ver `browser.rs`).
    if let Some(r) = crate::browser::peer_call(st, member, method, &params).await {
        return r;
    }
    // Las suscripciones: sus herramientas y los avisos que vuelven a la suscrita.
    if let Some(r) = crate::subscriptions::peer_call(st, member, method, &mut params).await {
        return r.map_err(code);
    }
    // La memoria de la voz se copia entre los equipos: no es una herramienta ni de una sesión.
    if method == crate::voice_memory::SYNC_METHOD {
        return voice_memory_sync(st, params).await;
    }
    // La clave de utebo/ia, también (va cifrada de punta a punta por este canal).
    if method == crate::utebo::SYNC_METHOD {
        return crate::utebo::peer_answer(st, params).await;
    }
    if !PEER_TOOLS.contains(&method) {
        return Err(code(bad_request(format!(
            "«{method}» no se puede pedir desde otro equipo"
        ))));
    }
    let me = Machine::of(st);
    let caller = params.as_object_mut().and_then(|p| p.remove("caller"));
    // Las alertas son del equipo, no de una sesión: las pide `nido alerts`.
    if method == "alerts" {
        let NoArgs {} = args_of(params).map_err(code)?;
        return Ok(fit_alerts(local_alerts(st, &me).await, MAX_READ));
    }
    let caller = Caller::remote(&me, member, caller).map_err(code)?;
    run_tool(st, &me, &caller, method, params)
        .await
        .map_err(code)
}

/// Otro equipo junta su memoria de la voz con la de aquí (`voice_memory::SYNC_METHOD`): lo que
/// contesta es lo que tiene este y lo suyo que le falta a él (`VoiceMemory::answer`).
async fn voice_memory_sync(st: &AppState, params: Value) -> e2e::PeerResult {
    let req: crate::voice_memory::SyncRequest =
        serde_json::from_value(params).map_err(|e| (400, format!("petición no válida: {e}")))?;
    let memory = st.voice_memory.clone();
    let reply = tokio::task::spawn_blocking(move || memory.answer(req))
        .await
        .map_err(|e| (500, e.to_string()))?
        .map_err(|e| (500, e.to_string()))?;
    serde_json::to_value(reply).map_err(|e| (500, e.to_string()))
}

/// Una alerta sin leer, para `nido alerts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertOut {
    /// El nombre del equipo.
    pub machine: String,
    pub machine_id: String,
    /// La sesión que la mandó (`<equipo>/<id>`, como en `sessions`) y su nombre.
    pub session: String,
    pub name: String,
    pub text: String,
    pub at: u64,
}

/// Las alertas sin leer de las sesiones de aquí.
async fn local_alerts(st: &AppState, me: &Machine) -> Vec<AlertOut> {
    st.scan().await;
    st.views
        .borrow()
        .sessions
        .iter()
        .flat_map(|v| {
            v.alerts.iter().map(|a| AlertOut {
                machine: me.name.clone(),
                machine_id: me.key().to_owned(),
                session: me.shown(&v.id),
                name: v.name.clone(),
                text: a.text.clone(),
                at: a.at,
            })
        })
        .collect()
}

/// Las alertas para otro equipo: `{alerts: [...]}` con las más nuevas que quepan en `max` bytes
/// de JSON y, si no cupieron todas, `truncated: true`.
pub fn fit_alerts(mut list: Vec<AlertOut>, max: usize) -> Value {
    list.sort_by_key(|a| std::cmp::Reverse(a.at));
    let truncated = fit_list(&mut list, max, r#"{"alerts":[],"truncated":true}"#.len());
    let mut out = json!({ "alerts": list });
    if truncated {
        out["truncated"] = true.into();
    }
    out
}

/// Deja en `list` los primeros que caben en `max` bytes de JSON, con `used` ya ocupados por lo
/// de alrededor. `true` si sobraba alguno.
fn fit_list<T: Serialize>(list: &mut Vec<T>, max: usize, mut used: usize) -> bool {
    let mut keep = 0;
    for e in list.iter() {
        let n = json_len(e) + 1;
        if used + n > max {
            break;
        }
        used += n;
        keep += 1;
    }
    let truncated = keep < list.len();
    list.truncate(keep);
    truncated
}

/// `GET /api/v1/mcp/alerts`: las alertas sin leer de todos los equipos del grupo, para `nido
/// alerts` (con el token principal, sin sesión): `{alerts: [...], unreachable?: [...]}`, de la
/// más antigua a la más nueva. A cada equipo se le pregunta a la vez, `FAN_OUT` como mucho.
pub async fn api_alerts(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(f) = main_token(&st, &headers) {
        return f.into_response();
    }
    let me = Machine::of(&st);
    let (local, remote) = tokio::join!(
        local_alerts(&st, &me),
        ask_others(&st, &me, "alerts", json!({}))
    );
    let mut alerts = local;
    let mut unreachable = vec![];
    for (m, r) in remote {
        let list = r
            .and_then(|v| list_of::<AlertOut>(&v, "alerts"))
            .and_then(|l| {
                l.iter()
                    .map(|a| {
                        let v = relabel(&me, m, to_json(a)?);
                        serde_json::from_value(v)
                            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
                    })
                    .collect::<Result<Vec<AlertOut>, Fail>>()
            });
        match list {
            Ok(list) => alerts.extend(list),
            Err(f) => unreachable.push(unreachable_entry(m, &f)),
        }
    }
    alerts.sort_by_key(|a| a.at);
    let mut out = json!({ "alerts": alerts });
    if !unreachable.is_empty() {
        out["unreachable"] = unreachable.into();
    }
    Json(out).into_response()
}

/// Lo que contesta otro equipo en `key` (una lista), o el error de que no se entiende.
pub(crate) fn list_of<T: DeserializeOwned>(v: &Value, key: &str) -> Result<Vec<T>, Fail> {
    serde_json::from_value(v.get(key).cloned().unwrap_or(Value::Null)).map_err(|_| {
        fail(
            StatusCode::BAD_GATEWAY,
            "respuesta no válida del otro equipo",
        )
    })
}

/// Un equipo que no contestó: `{machine, machine_id, error}`.
pub(crate) fn unreachable_entry(m: &Member, f: &Fail) -> Value {
    json!({ "machine": Machine::name_of(m), "machine_id": m.id, "error": i18n::tr(&f.1) })
}

/// Pide `method` a todos los demás equipos del grupo a la vez, `FAN_OUT` como mucho a cada uno.
pub(crate) async fn ask_others<'m>(
    st: &AppState,
    me: &'m Machine,
    method: &str,
    params: Value,
) -> Vec<(&'m Member, Result<Value, Fail>)> {
    futures_util::future::join_all(me.others.iter().map(|m| {
        let params = params.clone();
        async move {
            let r = tokio::time::timeout(FAN_OUT, st.peer_member(m, method, params)).await;
            let r = match r {
                Ok(r) => r.map_err(peer_fail),
                Err(_) => Err(fail(
                    StatusCode::GATEWAY_TIMEOUT,
                    "el otro equipo no contesta",
                )),
            };
            (m, r)
        }
    }))
    .await
}

/// Pide `method` a otro equipo del grupo de parte de `caller` (una sesión de aquí) y devuelve lo
/// que conteste, con la sesión que traiga escrita como se escribe aquí (`relabel`).
pub(crate) async fn forward(
    st: &AppState,
    me: &Machine,
    caller: &Caller,
    machine: &Member,
    method: &str,
    mut params: Value,
) -> Reply {
    params["caller"] = caller.forwarded();
    let v = st
        .peer_member(machine, method, params)
        .await
        .map_err(peer_fail)?;
    Ok(relabel(me, machine, v))
}

/// Una sesión de otro equipo (`v`, con `session`) como se ve desde aquí: su dirección con la
/// etiqueta de ese equipo aquí (`Machine::label_of`), y el equipo por su nombre y su id en el
/// grupo, no por lo que diga él.
pub(crate) fn relabel(me: &Machine, m: &Member, mut v: Value) -> Value {
    let Some(o) = v.as_object_mut() else {
        return v;
    };
    let Some(session) = o.get("session").and_then(Value::as_str) else {
        return v;
    };
    let id = session.rsplit_once('/').map_or(session, |x| x.1).to_owned();
    o.insert("session".into(), format!("{}/{id}", me.label_of(m)).into());
    o.insert("machine".into(), Machine::name_of(m).into());
    o.insert("machine_id".into(), m.id.clone().into());
    v
}

/// Los argumentos para otro equipo, con la sesión por su id (allí es de aquí).
fn with_session(mut args: Value, id: &str) -> Value {
    args["session"] = id.into();
    args
}

/// Cuánto retiene una recogida mientras no se sabe cuál es el Claude de la sesión.
const WAIT_UNKNOWN: Duration = Duration::from_secs(2);

/// `GET /api/v1/mcp/inbox`: lo que espera en la bandeja de la sesión que llama, del más antiguo
/// al más nuevo (`{messages: [...]}`, cada uno con su intento, `try`). Si no hay nada, espera a
/// que llegue algo (25 s como mucho; luego, vacío). Lo que su `nido mcp` no dijo que metió
/// vuelve a salir en la siguiente; lo metido, solo si no se ve en la transcripción (ver
/// `check_delivery`). Antes de volver a dar algo se mira la transcripción: lo que ya está no se
/// da otra vez.
pub async fn api_inbox(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let caller = match authorize(&st, &headers).await {
        Ok(s) => s,
        Err(f) => return f.into_response(),
    };
    match own_claude(&st, &caller.id, &headers).await {
        Ok(Claim::Yes) => {}
        // Aún no se sabe de quién es (arranca, o se está reiniciando y este es el `nido mcp` de
        // antes): nada, y sin contar como channel, para que vuelva a preguntar enseguida.
        Ok(_) => {
            tokio::time::sleep(st.inbox.poll_wait().min(WAIT_UNKNOWN)).await;
            return Json(json!({ "messages": [] })).into_response();
        }
        Err(f) => return f.into_response(),
    }
    // Sin channel (Claude tiraría los mensajes), o mientras se mira su arranque: nada, y sin
    // contar como channel. Lo que espera sigue en la cola. Con la conversación en segundo plano,
    // en cambio, se espera como siempre (`poll_from` no da nada mientras esté retenida): al volver
    // al primer plano se entrega enseguida, sin esperar a la siguiente recogida.
    if st.inbox.held(&caller.id) && st.inbox.refusal(&caller.id) != Some(inbox::Refusal::Parked) {
        let wait = match st.inbox.refusal(&caller.id) {
            Some(_) => st.inbox.poll_wait(),
            None => st.inbox.poll_wait().min(WAIT_UNKNOWN),
        };
        tokio::time::sleep(wait).await;
        return Json(json!({ "messages": [] })).into_response();
    }
    check_delivery(&st, &caller.id, None).await;
    // Dónde se buscará lo que se dé (desde donde acabe al darlo: ver `poll_from`).
    let transcript = transcript_where(&st, &caller.id).await;
    let messages: Vec<Value> = st
        .inbox
        .poll_from(&caller.id, transcript)
        .await
        .into_iter()
        .map(|(m, n)| {
            let mut v = json!(m);
            v["try"] = n.into();
            v
        })
        .collect();
    Json(json!({ "messages": messages })).into_response()
}

/// `POST /api/v1/mcp/inbox/ack {ids: [...]}`: ya están en la sesión; fuera de su bandeja (los
/// de otras no se tocan).
pub async fn api_inbox_ack(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let caller = match authorize(&st, &headers).await {
        Ok(s) => s,
        Err(f) => return f.into_response(),
    };
    let a: AckArgs = match body_args(&body).and_then(args_of) {
        Ok(a) => a,
        Err(f) => return f.into_response(),
    };
    match own_claude(&st, &caller.id, &headers).await {
        Ok(Claim::Yes) => {}
        Ok(_) => return Json(json!({ "ok": true, "acked": 0 })).into_response(),
        Err(f) => return f.into_response(),
    }
    let acked = st.inbox.ack(&caller.id, &a.ids, a.tracked);
    Json(json!({ "ok": true, "acked": acked })).into_response()
}

/// Mira en la transcripción de `id` si ya entró lo dado a su `nido mcp` (desde donde se miró la
/// otra vez: ver `Inbox::scan_from`), y lo quita de su bandeja. Con `tick` (el rato desde la
/// vuelta anterior de `spawn_delivery_watch`), lo que sigue sin verse cuenta ese rato si Claude
/// no trabajaba (ver `clock_runs`), y se vuelve a dar o se deja (ver `inbox::step`). Sin
/// transcripción aún (un Claude nuevo que tiró el primer evento no escribe nada) también corre:
/// si no hay fichero, no está escribiendo.
pub async fn check_delivery(st: &AppState, id: &str, tick: Option<Duration>) {
    let mut silent = None;
    if let Some(path) = transcript_now(st, id).await {
        let Some(from) = st.inbox.scan_from(id, &path) else {
            return;
        };
        let scan = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || {
                let found = inbox::channel_deliveries(&path, from)?;
                let written = std::fs::metadata(&path)?.modified()?;
                Ok::<_, std::io::Error>((found, written))
            })
            .await
        };
        let Ok(Ok(((found, upto), written))) = scan else {
            // Ya no está (o no se puede leer): se buscará otra vez.
            st.inbox.forget_transcript(id);
            return;
        };
        if st.inbox.confirm(id, &path, upto, &found) > 0 {
            // Entregados: baja su `pending` en la lista.
            st.refresh.notify_one();
        }
        silent = Some(
            SystemTime::now()
                .duration_since(written)
                .unwrap_or_default(),
        );
    }
    let Some(elapsed) = tick else {
        return;
    };
    let runs = clock_runs(
        st.views.borrow().sessions.iter().find(|v| v.id == id),
        silent,
        st.inbox.transcript_quiet(),
    );
    st.inbox.tick(id, runs, elapsed);
}

/// ¿Corre el reloj de un mensaje emitido y aún no visto? Con la sesión viva, su Claude ni
/// trabajando (`busy`) ni esperándote (`waiting`: un permiso o una pregunta en pantalla; en esos
/// casos Claude Code guarda el evento y lo pasa a la conversación después, y darlo otra vez lo
/// duplicaría), y su transcripción sin escribirse (`silent`: cuánto hace; `None`, no la hay) en
/// `quiet.0`. Sin saber su estado, el rato es `quiet.1`, más largo; sin transcripción no se espera
/// ningún rato, porque entonces nada ha llegado a la conversación. Se supone que al compactar
/// Claude dice `busy` (no se ha podido comprobar).
fn clock_runs(
    v: Option<&SessionView>,
    silent: Option<Duration>,
    quiet: (Duration, Duration),
) -> bool {
    let Some(v) = v.filter(|v| v.alive) else {
        return false;
    };
    let status = v.claude.as_ref().and_then(|c| c.status.as_deref());
    let need = match status {
        Some("busy" | "waiting") => return false,
        Some(_) => quiet.0,
        None => quiet.1,
    };
    silent.is_none_or(|s| s >= need)
}

/// La bandeja de la sesión `id` solo la recoge (y confirma) el `nido mcp` de su Claude. Su pid
/// viene en `X-Nido-Mcp-Pid`; de ahí se sube por los padres hasta el primer Claude y se compara
/// con el de la sesión (`claude::session_claude`; ver `inbox::claim`). Si pasado el arranque no
/// se encuentra el de la sesión, se da a quien la pida, y se dice una vez por arranque.
async fn own_claude(st: &AppState, id: &str, headers: &HeaderMap) -> Result<Claim, Fail> {
    let Some(mcp) = headers
        .get("X-Nido-Mcp-Pid")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u32>().ok())
    else {
        return Ok(Claim::Yes);
    };
    let paths = st.paths.clone();
    let session = id.to_owned();
    let (ancestor, known, age) = tokio::task::spawn_blocking(move || {
        let procfs = claude::Procfs::default();
        let known = launch::holder_pid(&paths, &session)
            .and_then(|p| u32::try_from(p).ok())
            .and_then(|holder| claude::session_claude(&procfs, holder, &paths.home));
        // Sin el Claude de la sesión no hace falta subir.
        let ancestor = known.and_then(|_| claude::claude_ancestor(&procfs, mcp));
        let age = launch::holder_started(&paths, &session)
            .map(|t| SystemTime::now().duration_since(t).unwrap_or_default());
        (ancestor, known, age)
    })
    .await
    .unwrap_or((None, None, None));
    let starting = inbox::starting(age);
    let c = inbox::claim(true, ancestor, known, starting);
    if c == Claim::Yes && known.is_none() && st.inbox.unguarded(id) {
        eprintln!("nido: no encuentro el Claude de la sesión {id}; la bandeja no se protege");
    }
    match c {
        Claim::No => Err(fail(StatusCode::CONFLICT, "no es el Claude de esta sesión")),
        c => Ok(c),
    }
}

/// Con el token principal (las sesiones van con el de la consola, no con el de un teléfono) y
/// desde una sesión de aquí: cuál.
pub(crate) async fn authorize(st: &AppState, headers: &HeaderMap) -> Result<Session, Fail> {
    main_token(st, headers)?;
    caller(st, headers).await
}

/// Con el token principal, el de la consola (no el de un teléfono).
pub(crate) fn main_token(st: &AppState, headers: &HeaderMap) -> Result<(), Fail> {
    if let Some(token) = &st.token {
        let given = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if !given.is_some_and(|g| auth::ct_eq(g, token)) {
            return Err(fail(
                StatusCode::FORBIDDEN,
                "la API del MCP solo va con el token de este equipo",
            ));
        }
    }
    Ok(())
}

/// Los argumentos del cuerpo; vacío es `{}`.
fn body_args(body: &Bytes) -> Result<Value, Fail> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|e| {
        fail(
            StatusCode::BAD_REQUEST,
            format!("argumentos no válidos: {e}"),
        )
    })
}

/// La sesión que llama: la de `X-Nido-Session`, que tiene que existir aquí.
async fn caller(st: &AppState, headers: &HeaderMap) -> Result<Session, Fail> {
    let id = headers
        .get("x-nido-session")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();
    if id.is_empty() {
        return Err(not_from_session());
    }
    let found = st.registry.lock().await.get(id).cloned();
    found.ok_or_else(not_from_session)
}

fn not_from_session() -> Fail {
    fail(
        StatusCode::FORBIDDEN,
        "no se llamó desde una sesión de nido",
    )
}

pub(crate) fn args_of<T: DeserializeOwned>(args: Value) -> Result<T, Fail> {
    serde_json::from_value(args).map_err(|e| {
        fail(
            StatusCode::BAD_REQUEST,
            format!("argumentos no válidos: {e}"),
        )
    })
}

/// Dónde está la sesión `address` para quien llama. Para una de aquí, en este equipo o en otro
/// del grupo; para una de otro equipo, solo en este: lo que pide otro equipo no se pasa a un
/// tercero.
pub(crate) fn place<'a>(
    me: &Machine,
    caller: &Caller,
    address: &'a str,
) -> Result<Where<'a>, Fail> {
    if caller.local {
        return locate(me, address);
    }
    here(me, address)
        .map(Where::Here)
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "esa sesión no es de este equipo"))
}

/// La sesión de Claude de aquí con ese id.
pub(crate) async fn session_here(st: &AppState, id: &str) -> Result<Session, Fail> {
    st.registry
        .lock()
        .await
        .get(id)
        .filter(|s| s.claude.is_some())
        .cloned()
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "no existe esa sesión"))
}

fn to_json<T: Serialize>(v: &T) -> Reply {
    serde_json::to_value(v).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

pub(crate) fn bad_request(msg: String) -> Fail {
    fail(StatusCode::BAD_REQUEST, msg)
}

fn viewer() -> Hello {
    Hello {
        role: Role::Viewer,
        cols: 80,
        rows: 24,
    }
}

/// La pantalla de la sesión ahora (`None` si no está en marcha o no contesta).
async fn screen_of(st: &AppState, id: &str) -> Option<String> {
    let stream = server::holder_connect(st, id, viewer()).await.ok()?;
    let (rd, wr) = crate::ipc::split(stream);
    let mut scr = prompt::Screen::new(rd, wr);
    tokio::time::timeout(Duration::from_secs(3), scr.screen())
        .await
        .ok()?
        .ok()
}

/// Cómo está la sesión, con su menú si tiene uno en pantalla.
async fn status_of(st: &AppState, v: &SessionView) -> (Status, Option<Menu>) {
    if !v.alive {
        return (Status::Stopped, None);
    }
    let menu = screen_of(st, &v.id)
        .await
        .as_deref()
        .and_then(|t| question(v.provider.is_some(), t));
    let c = v.claude.as_ref();
    let running = c.is_some_and(|c| c.running);
    let busy = c.is_some_and(|c| c.status.as_deref() == Some("busy"));
    (status(true, running, busy, menu.is_some()), menu)
}

/// La pregunta pendiente en la pantalla `screen` de una sesión (`utebo`: de utebo/ia). El aviso
/// del clasificador del modo auto de una de utebo/ia no es una pregunta: nido lo quita (ver
/// `prompt::classifier_notice`). Lo mismo para `sessions`, `read`, `screen` y `answer`.
fn question(utebo: bool, screen: &str) -> Option<Menu> {
    if utebo && prompt::classifier_notice(screen) {
        None
    } else {
        prompt::parse(screen)
    }
}

/// ¿Está trabajando ahora la sesión de aquí `id`? (Para avisar antes de reiniciarla.)
pub(crate) async fn working(st: &AppState, id: &str) -> bool {
    match view(st, id).await {
        Some(v) => status_of(st, &v).await.0 == Status::Working,
        None => false,
    }
}

/// La sesión como la ve la web ahora mismo.
async fn view(st: &AppState, id: &str) -> Option<SessionView> {
    st.scan().await;
    st.views
        .borrow()
        .sessions
        .iter()
        .find(|v| v.id == id)
        .cloned()
}

/// `sessions`: para una de aquí, las de este equipo y, a la vez, las de los demás del grupo
/// (`FAN_OUT` como mucho cada uno; los que no contestan, en `unreachable`), en
/// `{sessions, unreachable?, truncated?}`. Para una de otro equipo, solo las de aquí.
async fn tool_sessions(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let NoArgs {} = args_of(args)?;
    if !caller.local {
        // A otro equipo va en un solo mensaje Noise: con tope, y diciendo si se recortó.
        return Ok(fit_sessions(local_sessions(st, me, caller).await, MAX_READ));
    }
    let who = json!({ "caller": caller.forwarded() });
    let (local, remote) = tokio::join!(
        local_sessions(st, me, caller),
        ask_others(st, me, "sessions", who)
    );
    let mut sessions: Vec<Value> = local.iter().map(to_json).collect::<Result<_, _>>()?;
    let (mut unreachable, mut truncated) = (vec![], false);
    for (m, r) in remote {
        match r.and_then(|v| list_of::<Value>(&v, "sessions").map(|l| (l, v))) {
            Ok((list, v)) => {
                truncated |= v["truncated"] == true;
                sessions.extend(list.into_iter().map(|e| relabel(me, m, e)));
            }
            Err(f) => unreachable.push(unreachable_entry(m, &f)),
        }
    }
    let mut out = json!({ "sessions": sessions });
    if !unreachable.is_empty() {
        out["unreachable"] = unreachable.into();
    }
    if truncated {
        out["truncated"] = true.into();
    }
    Ok(out)
}

/// Las sesiones de Claude de este equipo, como las ve `caller`.
async fn local_sessions(st: &AppState, me: &Machine, caller: &Caller) -> Vec<Entry> {
    st.scan().await;
    let views: Vec<SessionView> = st
        .views
        .borrow()
        .sessions
        .iter()
        .filter(|v| v.claude.is_some())
        .cloned()
        .collect();
    let states = futures_util::future::join_all(views.iter().map(|v| status_of(st, v))).await;
    views
        .iter()
        .zip(states)
        .map(|(v, (s, _))| entry(st, me, caller, v, s))
        .collect()
}

/// La lista de `sessions` para otro equipo: `{sessions: [...]}` con las primeras que quepan en
/// `max` bytes de JSON y, si no cupieron todas, `truncated: true`.
pub fn fit_sessions(mut list: Vec<Entry>, max: usize) -> Value {
    let truncated = fit_list(&mut list, max, r#"{"sessions":[],"truncated":true}"#.len());
    let mut out = json!({ "sessions": list });
    if truncated {
        out["truncated"] = true.into();
    }
    out
}

/// Los turnos que `reader` aún no ha leído de la conversación de `target`, y su posición hasta el
/// final; con `last`, los `last` últimos, sin mover la posición.
async fn unread_turns(
    st: &AppState,
    reader: &str,
    target: &str,
    link: &ClaudeLink,
    last: Option<usize>,
) -> Result<Vec<Turn>, Fail> {
    let Some(path) = server::transcript_of(st, link) else {
        // Un Claude recién abierto aún no ha escrito nada.
        return Ok(vec![]);
    };
    let internal = |e: String| fail(StatusCode::INTERNAL_SERVER_ERROR, e);
    if let Some(n) = last {
        return tokio::task::spawn_blocking(move || last_turns(&path, n))
            .await
            .map_err(|e| internal(e.to_string()))?
            .map_err(|e| internal(e.to_string()));
    }
    // Dos lecturas a la vez de la misma sesión: la que llega tarde al cursor vuelve a leer desde
    // donde lo dejó la otra, para no devolver dos veces lo mismo.
    loop {
        let from = st.mcp_cursors.get(reader, target, &path);
        let p = path.clone();
        let chunk = tokio::task::spawn_blocking(move || transcript::read_chunk(&p, from, None))
            .await
            .map_err(|e| internal(e.to_string()))?
            .map_err(|e| internal(e.to_string()))?;
        if st
            .mcp_cursors
            .advance(reader, target, &path, from, chunk.offset)
        {
            return Ok(turns(chunk.items));
        }
    }
}

/// Los `n` últimos turnos, leyendo solo el final de la transcripción (y más hacia atrás si en ese
/// trozo no salen bastantes).
pub fn last_turns(path: &Path, n: usize) -> std::io::Result<Vec<Turn>> {
    let len = std::fs::metadata(path)?.len();
    let mut window = TAIL;
    loop {
        let from = line_start(path, len.saturating_sub(window))?;
        let mut t = turns(transcript::read_chunk(path, from, None)?.items);
        if t.len() >= n || from == 0 {
            t.drain(..t.len().saturating_sub(n));
            return Ok(t);
        }
        window = window.saturating_mul(4);
    }
}

/// El principio de la primera línea entera a partir de `at` (lo de antes es media línea).
fn line_start(path: &Path, at: u64) -> std::io::Result<u64> {
    use std::io::{BufRead, Seek, SeekFrom};
    if at == 0 {
        return Ok(0);
    }
    let mut f = std::io::BufReader::new(std::fs::File::open(path)?);
    f.seek(SeekFrom::Start(at - 1))?;
    let mut skipped = Vec::new();
    let read = f.read_until(b'\n', &mut skipped)?;
    Ok(at - 1 + read as u64)
}

/// Cómo está la sesión `id` ahora. Hace un `scan()` entero (todas las sesiones) cada vez, también
/// en cada `status` que pide la espera de otro equipo (cada 2 s): aún sin mirar solo la pedida.
async fn poll_status(st: &AppState, id: &str) -> (Status, Option<Menu>) {
    match view(st, id).await {
        Some(v) => status_of(st, &v).await,
        None => (Status::Stopped, None),
    }
}

/// La transcripción de ahora de la sesión `id`, si ya la tiene.
async fn transcript_now(st: &AppState, id: &str) -> Option<PathBuf> {
    transcript_where(st, id)
        .await
        .filter(|p| p.parent() != Some(Path::new("")))
}

/// La transcripción de la conversación de `id` (guardada en la bandeja tras encontrarla la
/// primera vez, y buscada fuera del runtime) o, si su Claude aún no la ha escrito, su nombre
/// (`<session_id>.jsonl`, ver `inbox::Mark`). `None`: la sesión no tiene Claude.
async fn transcript_where(st: &AppState, id: &str) -> Option<PathBuf> {
    let link = st
        .registry
        .lock()
        .await
        .get(id)
        .and_then(|s| s.claude.clone())?;
    let config = link
        .config_dir
        .clone()
        .unwrap_or_else(|| claude::default_config_dir(&st.paths.home));
    let conversation = format!("{}\n{}", link.session_id, config.display());
    if let Some(p) = st.inbox.transcript(id, &conversation) {
        return Some(p);
    }
    let sid = link.session_id.clone();
    let found = tokio::task::spawn_blocking(move || transcript::find(&config, &sid))
        .await
        .ok()
        .flatten();
    match found {
        Some(p) => {
            st.inbox.set_transcript(id, &conversation, p.clone());
            Some(p)
        }
        None => Some(PathBuf::from(format!("{}.jsonl", link.session_id))),
    }
}

/// Lo que devuelve `read` de `s` para `reader`, con el estado y el menú que se acaban de ver: lo
/// nuevo de su conversación (o los `last` últimos turnos) y la pregunta, recortado a `MAX_READ`.
async fn read_out(
    st: &AppState,
    reader: &str,
    s: &Session,
    state: Status,
    menu: Option<Menu>,
    last: Option<usize>,
) -> Result<ReadOut, Fail> {
    // Mientras se esperaba pudo empezar otra conversación (`/clear`).
    let link = st
        .registry
        .lock()
        .await
        .get(&s.id)
        .and_then(|x| x.claude.clone())
        .or_else(|| s.claude.clone())
        .expect("sesión de Claude");
    let turns = unread_turns(st, reader, &s.id, &link, last).await?;
    // Si la pregunta es la de confiar en la carpeta, se dice: `answer` no la contesta, y así lo
    // sabe la madre en cuanto la lee (sale unos segundos después de `open`).
    let note = match menu {
        Some(_) => screen_of(st, &s.id)
            .await
            .filter(|scr| prompt::trust_screen(scr))
            .map(|_| i18n::tr(&trust_note(&s.cwd, s.opened_by.is_some()))),
        None => None,
    };
    let mut out = ReadOut {
        state,
        turns,
        question: menu.as_ref().map(Question::from),
        truncated: false,
        delivery_error: delivery_error(st, &s.id),
        note,
    };
    fit(&mut out, MAX_READ);
    Ok(out)
}

/// `read` de la sesión `at` (aquí o, para una de aquí, en otro equipo), sin esperar. Con
/// `limit` (la lectura del final de una espera), a otro equipo se le espera eso como mucho.
async fn read_at(
    st: &AppState,
    me: &Machine,
    caller: &Caller,
    at: &Where<'_>,
    last: Option<usize>,
    limit: Option<Duration>,
) -> Reply {
    match at {
        Where::Here(id) => {
            let s = session_here(st, id).await?;
            let (state, menu) = poll_status(st, id).await;
            to_json(&read_out(st, &caller.reader(), &s, state, menu, last).await?)
        }
        Where::There { machine, id } => {
            let mut args = json!({ "session": id });
            if let Some(n) = last {
                args["last"] = n.into();
            }
            let ask = forward(st, me, caller, machine, "read", args);
            match limit {
                None => ask.await,
                Some(l) => tokio::time::timeout(l, ask)
                    .await
                    .unwrap_or_else(|_| Err(no_answer())),
            }
        }
    }
}

/// Cómo está la sesión `id` de aquí y, con `msg` (de `send`), si ya lo recogió y si ha contestado.
/// Vale para cualquier sesión, sea o no de Claude: también dice si vive una sesión madre. De una
/// que no es de Claude, solo si vive (`{state}`): nada de su pantalla ni de su bandeja.
async fn status_here(st: &AppState, id: &str, msg: Option<&str>) -> Result<StatusOut, Fail> {
    let found = st.registry.lock().await.get(id).map(|s| s.claude.is_some());
    let Some(claude) = found else {
        return Err(fail(StatusCode::NOT_FOUND, "no existe esa sesión"));
    };
    if !claude {
        let alive = view(st, id).await.is_some_and(|v| v.alive);
        return Ok(StatusOut {
            state: status(alive, false, false, false),
            question: None,
            taken: None,
            replied: None,
        });
    }
    let (state, menu) = poll_status(st, id).await;
    let (taken, replied) = match msg {
        Some(m) => (Some(st.inbox.taken(id, m)), Some(replied(st, id, m).await)),
        None => (None, None),
    };
    Ok(StatusOut {
        state,
        question: menu.as_ref().map(Question::from),
        taken,
        replied,
    })
}

/// ¿Ha escrito Claude algo en la conversación de `id` desde que se encoló `msg`? Sin marca (más
/// de `MARK_TTL`, o `nido serve` se reinició), no se sabe: no.
async fn replied(st: &AppState, id: &str, msg: &str) -> bool {
    let Some(mark) = st.mcp_marks.get(msg, id) else {
        return false;
    };
    if mark.replied {
        return true;
    }
    let Some(now) = transcript_now(st, id).await else {
        return false;
    };
    let seen = {
        let now = now.clone();
        tokio::task::spawn_blocking(move || replied_since(mark.path.as_deref(), mark.from, &now))
            .await
    };
    match seen {
        Ok(Ok((yes, upto))) => {
            st.mcp_marks.seen(msg, now, upto, yes);
            yes
        }
        _ => false,
    }
}

/// Lo que miran las esperas de la sesión `at` (aquí o en otro equipo), con la espera hasta
/// `until`: a otro equipo se le espera `STATUS_POLL` como mucho, o lo que quede.
async fn status_at(
    st: &AppState,
    me: &Machine,
    caller: &Caller,
    at: &Where<'_>,
    msg: Option<&str>,
    until: tokio::time::Instant,
) -> Result<Seen, Miss> {
    let v = match at {
        // Como en `read`: solo las de Claude.
        Where::Here(id) => async {
            session_here(st, id).await?;
            to_json(&status_here(st, id, msg).await?)
        }
        .await
        .map_err(Miss::Fatal)?,
        Where::There { machine, id } => {
            let mut args = json!({ "session": id });
            if let Some(m) = msg {
                args["msg"] = m.into();
            }
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            let ask = forward(st, me, caller, machine, "status", args);
            match tokio::time::timeout(STATUS_POLL.min(left).max(WAIT_STEP / 2), ask).await {
                Ok(Ok(v)) => v,
                Ok(Err(f)) if passing(&f) => return Err(Miss::Channel(f)),
                Ok(Err(f)) => return Err(Miss::Fatal(f)),
                Err(_) => return Err(Miss::Channel(no_answer())),
            }
        }
    };
    serde_json::from_value(v).map_err(|_| {
        Miss::Fatal(fail(
            StatusCode::BAD_GATEWAY,
            "respuesta no válida del otro equipo",
        ))
    })
}

async fn tool_status(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let raw = args.clone();
    let a: StatusArgs = args_of(args)?;
    match place(me, caller, &a.session)? {
        Where::Here(id) => to_json(&status_here(st, id, a.msg.as_deref()).await?),
        Where::There { machine, id } => {
            forward(st, me, caller, &machine, "status", with_session(raw, id)).await
        }
    }
}

async fn tool_read(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let a: ReadArgs = args_of(args)?;
    let at = place(me, caller, &a.session)?;
    // Para otro equipo no se espera aquí: el ida y vuelta por el hub dura 15 s como mucho. Espera
    // el nido de quien llama, preguntando cada poco.
    if !(a.wait && caller.local) {
        return read_at(st, me, caller, &at, a.last, None).await;
    }
    let read = || read_at(st, me, caller, &at, a.last, Some(STATUS_POLL));
    let total = wait_timeout(a.timeout_s);
    let until = tokio::time::Instant::now() + total;
    wait_then_read(
        || status_at(st, me, caller, &at, None, until),
        read,
        None,
        WAIT_STEP,
        total,
    )
    .await
}

async fn tool_send(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let a: SendArgs = args_of(args)?;
    let text = a.text.trim();
    if text.is_empty() {
        return Err(bad_request("falta el texto".into()));
    }
    if text.len() > MAX_PROMPT {
        return Err(bad_request(format!(
            "el texto pasa de {} KB",
            MAX_PROMPT / 1024
        )));
    }
    // Antes de buscarla: la que llama puede no ser de Claude, y saldría «no existe». La de otro
    // equipo no está aquí: su dirección ya da error en `place`.
    if caller.local && to_self(me, &a.session, &caller.id) {
        return Err(bad_request("no puedes mandarte mensajes a ti misma".into()));
    }
    let at = place(me, caller, &a.session)?;
    let mut out = match &at {
        Where::Here(id) => send_here(st, me, caller, id, text).await?,
        // Sin `wait`: se espera aquí.
        Where::There { machine, id } => {
            let args = json!({ "session": id, "text": text });
            forward(st, me, caller, machine, "send", args).await?
        }
    };
    // Como en `read`: para otro equipo, sin esperar aquí.
    let Some(secs) = a.wait.filter(|&w| w > 0 && caller.local) else {
        return Ok(out);
    };
    // Un nido antiguo no da el id: sin él no se sabe si lo recogió, y se espera solo el rato de
    // recogida.
    let msg = out["msg_id"].as_str().map(str::to_owned);
    let total = wait_timeout(Some(secs));
    let until = tokio::time::Instant::now() + total;
    let read = wait_then_read(
        || status_at(st, me, caller, &at, msg.as_deref(), until),
        || read_at(st, me, caller, &at, None, Some(STATUS_POLL)),
        Some(PICKUP),
        WAIT_STEP,
        total,
    )
    .await;
    // El mensaje ya está en la cola: lo que falle al esperar no lo deshace.
    out["read"] = read.unwrap_or_else(|f| json!({ "error": i18n::tr(&f.1) }));
    Ok(out)
}

/// Encola el mensaje para la sesión `id` de aquí: `{status, note?, msg_id}`.
async fn send_here(st: &AppState, me: &Machine, caller: &Caller, id: &str, text: &str) -> Reply {
    let s = session_here(st, id).await?;
    let alive = view(st, &s.id).await.is_some_and(|v| v.alive);
    let holder = launch::holder_started(&st.paths, &s.id)
        .map(|t| SystemTime::now().duration_since(t).unwrap_or_default());
    let d = decide(&Dest {
        alive,
        channel: st.inbox.channel(&s.id),
        started: Some(started(holder, st.inbox.uptime())),
        mine: caller.owns(me, s.opened_by.as_deref()),
        refused: st.inbox.refusal(&s.id),
    })?;
    let msg = Msg {
        id: server::uuid_v4(),
        from: caller.name.clone(),
        from_id: caller.address(),
        machine: caller.machine_name.clone(),
        text: text.to_owned(),
        at: now_ms(),
        notice: None,
    };
    let msg_id = msg.id.clone();
    // Dónde está su conversación antes de mandarlo: lo que escriba Claude después es la respuesta.
    let path = transcript_now(st, &s.id).await;
    let len = path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map_or(0, |m| m.len());
    st.mcp_marks.put(&msg_id, &s.id, path, len, Instant::now());
    st.inbox
        .push(&s.id, msg)
        .map_err(|_| fail(StatusCode::CONFLICT, "la bandeja de esa sesión está llena"))?;
    // Su `pending` en la lista (la web y la app lo enseñan con la sesión parada), ya.
    st.refresh.notify_one();
    let mut out = json!({ "status": d.status, "msg_id": msg_id });
    if let Some(note) = d.note {
        out["note"] = i18n::tr(note).into();
    }
    Ok(out)
}

async fn tool_open(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let raw = args.clone();
    let a: OpenArgs = args_of(args)?;
    if !caller.local && !me.is_me(&a.machine) {
        return Err(bad_request(format!(
            "«{}» no es este equipo",
            a.machine.trim()
        )));
    }
    if caller.local
        && let Some(m) = me.find(&a.machine)?
    {
        // Allí, el equipo por su id: es el suyo.
        let mut args = raw;
        args["machine"] = m.id.clone().into();
        return forward(st, me, caller, m, "open", args).await;
    }
    let cwd = server::expand_home(&st.paths.home, Some(PathBuf::from(a.folder.trim())));
    if !cwd.is_absolute() {
        return Err(bad_request(format!(
            "«{}» no es una ruta completa",
            cwd.display()
        )));
    }
    if !cwd.is_dir() {
        return Err(bad_request(format!(
            "no existe la carpeta {}",
            cwd.display()
        )));
    }
    let model = a.model.as_deref().map(str::trim).map(str::to_owned);
    if let Some(m) = model.as_deref()
        && (m.is_empty() || m.starts_with('-'))
    {
        return Err(bad_request(format!("modelo no válido: {m:?}")));
    }
    if model
        .as_deref()
        .is_some_and(|m| m.chars().count() > MAX_MODEL)
    {
        return Err(bad_request(format!(
            "el modelo pasa de {MAX_MODEL} caracteres"
        )));
    }
    // La hija es de Claude: un modelo de utebo/ia no lo conoce.
    if let Some(m) = model.as_deref()
        && st.utebo.is_model(m)
    {
        return Err(bad_request(format!(
            "«{m}» es un modelo de utebo/ia: open abre sesiones de Claude"
        )));
    }
    if a.prompt.trim().is_empty() {
        return Err(bad_request("falta el mensaje".into()));
    }
    if a.prompt.trim().len() > MAX_PROMPT {
        return Err(bad_request(format!(
            "el mensaje pasa de {} KB",
            MAX_PROMPT / 1024
        )));
    }
    let opener = caller.address();
    let message = first_message(&caller.name, &caller.machine_name, &opener, a.prompt.trim());
    // Sin caracteres de control y con tope (`clean_name`); vacío, el de la carpeta.
    let name = a.name.as_deref().map(clean_name).filter(|n| !n.is_empty());
    let created = {
        let mut reg = st.registry.lock().await;
        // Con tope también las de aquí (las abiertas con `open` desde este equipo, de cualquier
        // sesión): una sesión desbocada no llena el equipo de Claudes.
        let from = format!("{}/", caller.machine_key);
        let alive = reg
            .sessions()
            .iter()
            .filter(|s| s.opened_by.as_deref().is_some_and(|o| o.starts_with(&from)))
            .map(|s| launch::is_alive(&st.paths, &s.id));
        if !open_allowed(alive) {
            return Err(fail(
                StatusCode::CONFLICT,
                if caller.local {
                    "demasiadas sesiones abiertas con open en este equipo; cierra alguna"
                } else {
                    "demasiadas sesiones abiertas desde ese equipo; cierra alguna"
                },
            ));
        }
        let session = opened_session(&reg, cwd, name, model.as_deref(), &message, opener);
        reg.add(session).map_err(Fail::from)?
    };
    let hold = st.launching(&created.id);
    if let Err(e) = launch::start(&st.paths, st.launcher, &created.id, None) {
        // Que no quede apuntada una sesión que no arrancó.
        let _ = st.registry.lock().await.remove(&created.id);
        return Err(fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("no se pudo arrancar: {e}"),
        ));
    }
    server::wait_alive(st, &created.id).await;
    st.launched(&created.id, hold);
    st.refresh.notify_one();
    // La pregunta de confiar en la carpeta sale unos segundos después: no se espera aquí (a otro
    // equipo se le contesta en 15 s como mucho). La dice `read` (ver `trust_note`).
    let Some(v) = view(st, &created.id).await else {
        return Err(fail(StatusCode::NOT_FOUND, "no existe esa sesión"));
    };
    let (state, _) = status_of(st, &v).await;
    to_json(&entry(st, me, caller, &v, state))
}

/// Lo que se dice de una sesión en la pregunta de confiar en su carpeta (en `read`, y el error
/// de `answer`). Si la abrió otra con `open` (`opened`), al usuario ya se le ha avisado (ver
/// `AppState::trust_waiting`); si no, la tiene delante.
fn trust_note(cwd: &Path, opened: bool) -> String {
    if opened {
        format!(
            "la sesión espera a que el usuario confíe en la carpeta {}; solo el usuario puede \
             hacerlo (ya se le ha avisado)",
            cwd.display()
        )
    } else {
        format!(
            "la sesión espera a que el usuario confíe en la carpeta {}; solo el usuario puede \
             hacerlo",
            cwd.display()
        )
    }
}

/// La sesión que apunta `open` en el registro (sin arrancarla): con el nombre pedido o uno libre
/// sacado de la carpeta.
fn opened_session(
    reg: &Registry,
    cwd: PathBuf,
    name: Option<String>,
    model: Option<&str>,
    message: &str,
    opened_by: String,
) -> Session {
    let name = name.unwrap_or_else(|| name_for(&cwd, |n| reg.by_name(n).is_some()));
    let sid = server::uuid_v4();
    Session {
        id: new_id(),
        argv: open_argv(&name, &sid, model, message),
        name,
        cwd,
        env: vec![],
        autostart: true,
        created: now(),
        claude: Some(ClaudeLink {
            session_id: sid,
            config_dir: None,
            account: None,
            inside_shell: false,
        }),
        folder: None,
        finished: 0,
        stopped: 0,
        seen: 0,
        opened_by: Some(opened_by),
        alerts: vec![],
        provider: None,
        privileged: false,
        browser: None,
    }
}

async fn tool_answer(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let raw = args.clone();
    let a: AnswerArgs = args_of(args)?;
    let id = match place(me, caller, &a.session)? {
        Where::Here(id) => id,
        Where::There { machine, id } => {
            return forward(st, me, caller, &machine, "answer", with_session(raw, id)).await;
        }
    };
    let s = session_here(st, id).await?;
    let what = answer_summary(a.option.as_deref(), a.text.as_deref());
    let r = answer_here(st, me, caller, &s, a).await;
    log_act(caller, &s, &what, &r);
    r?;
    // Para la tarjeta de la web y la app: «Contestada por «…»».
    if caller.privileged {
        st.answers.answered(&s.id, &caller.name, Instant::now());
    }
    Ok(json!({ "ok": true }))
}

/// `answer` en la sesión de aquí `s`, ya encontrada (lo que pase, al registro).
async fn answer_here(
    st: &AppState,
    me: &Machine,
    caller: &Caller,
    s: &Session,
    a: AnswerArgs,
) -> Result<(), Fail> {
    may_act(me, caller, s, Act::Answer)?;
    if a.option.is_none() && a.text.is_none() {
        return Err(fail(StatusCode::BAD_REQUEST, "falta la opción o el texto"));
    }
    let _one = st.turn(&s.id).await;
    let mut scr = screen_here(st, &s.id).await?;
    let screen = scr
        .screen()
        .await
        .map_err(|e| fail(StatusCode::CONFLICT, e))?;
    // Confiar en la carpeta es siempre del usuario (a él se le avisa: ver
    // `AppState::trust_waiting`). Para una privilegiada, mirando toda la pantalla (falla
    // cerrada: ver `prompt::trust_anywhere`).
    if prompt::trust_screen(&screen) || (caller.privileged && prompt::trust_anywhere(&screen)) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            trust_note(&s.cwd, s.opened_by.is_some()),
        ));
    }
    // La de qué cuenta usar la contesta nido (con «Exit Claude Code» se saldría de Claude).
    if prompt::other_account(&screen).is_some() {
        return Err(fail(StatusCode::FORBIDDEN, prompt::OTHER_ACCOUNT_ANSWER));
    }
    let Some(menu) = question(s.provider.is_some(), &screen) else {
        return Err(fail(
            StatusCode::CONFLICT,
            "no hay ninguna pregunta pendiente",
        ));
    };
    // Solo texto: el campo de texto del menú.
    let option = match a.option {
        Some(o) => o,
        None => menu
            .options
            .iter()
            .find(|o| o.input)
            .map(|o| o.n.map_or_else(|| o.label.clone(), |n| n.to_string()))
            .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "la pregunta no admite texto libre"))?,
    };
    let req = prompt::Request {
        questions: vec![],
        option: Some(option),
        suggestion: None,
        message: None,
        form: None,
        text: a.text,
        expect: None,
    };
    prompt::answer(&mut scr, &req)
        .await
        .map_err(|e| fail(StatusCode::CONFLICT, e))
}

/// La pantalla de una sesión de aquí para leerla o teclear en ella (como `answer`).
async fn screen_here(
    st: &AppState,
    id: &str,
) -> Result<prompt::Screen<crate::ipc::ReadHalf, crate::ipc::WriteHalf>, Fail> {
    let Ok(stream) = server::holder_connect(st, id, viewer()).await else {
        return Err(fail(StatusCode::CONFLICT, "la sesión no está en marcha"));
    };
    let (rd, wr) = crate::ipc::split(stream);
    Ok(prompt::Screen::new(rd, wr))
}

/// Cuántas líneas de antes de la pantalla da `screen` como mucho (luego se recortan a
/// `MAX_READ`).
pub const MAX_SCREEN_LINES: usize = 2000;

/// Dónde está el cursor en `screen` (fila y columna, desde 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CursorAt {
    pub row: u16,
    pub col: u16,
}

/// Lo que devuelve `screen`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScreenOut {
    pub state: Status,
    /// Lo que se ve, en texto plano (una línea por fila).
    pub screen: String,
    /// Un guardián de antes no lo sabe dar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<CursorAt>,
    /// Con `lines`: las últimas líneas de antes de la pantalla.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<Question>,
    /// La pregunta es la de confiar en la carpeta (ver `trust_note`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Se quitaron líneas de antes (las más antiguas) para no pasar de `MAX_READ`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// Las últimas `n` líneas de antes de la pantalla, en texto plano: el historial (`history`, con
/// la pantalla al final y con colores) sin la pantalla (`screen`, ya en texto plano). Si el final
/// del historial no es la pantalla tal cual (cambió entre medias, o en Windows, que parte las
/// filas de otra manera), se quitan tantas líneas como tiene.
pub fn lines_before(history: &str, screen: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let history = prompt::strip_sgr(history);
    let history = history.trim_end();
    let screen = screen.trim_end();
    let rest = match history.strip_suffix(screen) {
        Some(p) if p.is_empty() || p.ends_with('\n') => p,
        _ => {
            let all: Vec<&str> = history.lines().collect();
            let keep = all.len().saturating_sub(screen.lines().count());
            let cut: usize = all[..keep].iter().map(|l| l.len() + 1).sum();
            &history[..cut.min(history.len())]
        }
    };
    let lines: Vec<&str> = rest.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Recorta la salida de `screen` a `max` bytes de JSON: fuera las líneas de antes más antiguas.
pub fn fit_screen(out: &mut ScreenOut, max: usize) {
    loop {
        let total = json_len(out);
        if total <= max || out.before.is_none() {
            return;
        }
        out.truncated = true;
        let before = out.before.as_mut().expect("líneas de antes");
        // Lo que sobra, más el resto de la línea en la que cae.
        let mut at = (total - max).min(before.len());
        while !before.is_char_boundary(at) {
            at += 1;
        }
        match before[at..].find('\n') {
            Some(i) => {
                before.drain(..at + i + 1);
            }
            None => out.before = None,
        }
    }
}

/// `screen`: la pantalla de una sesión en texto plano, el cursor, la pregunta pendiente y, con
/// `lines`, lo de antes. Solo una privilegiada.
async fn tool_screen(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let raw = args.clone();
    let a: ScreenArgs = args_of(args)?;
    let id = match place(me, caller, &a.session)? {
        Where::Here(id) => id,
        Where::There { machine, id } => {
            privileged_only(caller, Act::Screen)?;
            return forward(st, me, caller, &machine, "screen", with_session(raw, id)).await;
        }
    };
    let s = session_here(st, id).await?;
    let lines = a.lines.map(|n| n.min(MAX_SCREEN_LINES)).filter(|&n| n > 0);
    let what = match lines {
        Some(n) => format!("lee la pantalla y {n} líneas de antes"),
        None => "lee la pantalla".to_owned(),
    };
    let r = screen_out(st, me, caller, &s, lines).await;
    // Los «no», siempre; las lecturas, una por minuto y sesión como mucho.
    if r.is_err() || st.acts.screen_log_due(&s.id, Instant::now()) {
        log_act(caller, &s, &what, &r);
    }
    to_json(&r?)
}

/// Lo de `screen` en la sesión de aquí `s`, ya encontrada (lo que pase, al registro).
async fn screen_out(
    st: &AppState,
    me: &Machine,
    caller: &Caller,
    s: &Session,
    lines: Option<usize>,
) -> Result<ScreenOut, Fail> {
    may_act(me, caller, s, Act::Screen)?;
    let Some(v) = view(st, &s.id).await.filter(|v| v.alive) else {
        return Err(fail(StatusCode::CONFLICT, "la sesión no está en marcha"));
    };
    let mut scr = screen_here(st, &s.id).await?;
    let (text, cursor) = scr
        .screen_cursor()
        .await
        .map_err(|e| fail(StatusCode::CONFLICT, e))?;
    let plain = prompt::strip_sgr(&text).trim_end().to_owned();
    let before = match lines {
        Some(n) => {
            let history = scr
                .history()
                .await
                .map_err(|e| fail(StatusCode::CONFLICT, e))?;
            Some(lines_before(&history, &plain, n))
        }
        None => None,
    };
    let menu = question(v.provider.is_some(), &text);
    let c = v.claude.as_ref();
    let running = c.is_some_and(|c| c.running);
    let busy = c.is_some_and(|c| c.status.as_deref() == Some("busy"));
    // Como lo mira `type` o `keys`: en toda la pantalla. Sin menú, puede ser texto citado.
    let note = match (prompt::trust_anywhere(&text), menu.is_some()) {
        (false, _) => None,
        (true, true) => Some(i18n::tr(&trust_note(&s.cwd, s.opened_by.is_some()))),
        (true, false) => Some(i18n::tr(TRUST_QUOTED)),
    };
    let mut out = ScreenOut {
        state: status(true, running, busy, menu.is_some()),
        screen: plain,
        cursor: cursor.map(|(row, col)| CursorAt { row, col }),
        before,
        question: menu.as_ref().map(Question::from),
        note,
        truncated: false,
    };
    fit_screen(&mut out, MAX_READ);
    Ok(out)
}

/// La nota de `screen` si en la pantalla están las frases de la pregunta de la carpeta pero no
/// se ve su menú.
pub const TRUST_QUOTED: &str = "la pantalla parece preguntar si confiar en la carpeta (puede ser \
    texto citado): mientras se vea, ni `type` ni `keys`";

/// Un «no» de `prompt::ready_for_keys` (o de `prompt::press`): la pregunta de la carpeta, 403;
/// lo demás, 409.
fn not_ready(e: String) -> Fail {
    let code = if e == prompt::TRUST_KEYS {
        StatusCode::FORBIDDEN
    } else {
        StatusCode::CONFLICT
    };
    fail(code, e)
}

/// `type`: pega un texto en la terminal de una sesión y pulsa Enter, como si lo escribiera el
/// usuario (un turno suyo, no un mensaje del channel; si trabaja, Claude lo deja en cola). Solo
/// una privilegiada, solo si se ve la caja de Claude y nunca con la pregunta de confiar en la
/// carpeta en pantalla.
async fn tool_type(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let raw = args.clone();
    let a: TypeArgs = args_of(args)?;
    let text = a.text.trim();
    if text.is_empty() {
        return Err(bad_request("falta el texto".into()));
    }
    if text.len() > MAX_PROMPT {
        return Err(bad_request(format!(
            "el texto pasa de {} KB",
            MAX_PROMPT / 1024
        )));
    }
    let id = match place(me, caller, &a.session)? {
        Where::Here(id) => id,
        Where::There { machine, id } => {
            privileged_only(caller, Act::Type)?;
            return forward(st, me, caller, &machine, "type", with_session(raw, id)).await;
        }
    };
    let s = session_here(st, id).await?;
    let what = format!("escribe un texto de {} caracteres", text.chars().count());
    let r = async {
        may_act(me, caller, &s, Act::Type)?;
        let _one = st.turn(&s.id).await;
        let mut scr = screen_here(st, &s.id).await?;
        let holder = launch::holder_pid(&st.paths, &s.id);
        let mut seen = st.acts.box_seen(&s.id, holder);
        let ready = prompt::wait_ready(&mut scr, false, &mut seen).await;
        if seen {
            st.acts.saw_box(&s.id, holder);
        }
        ready.map_err(not_ready)?;
        prompt::send_message(&mut scr, text)
            .await
            .map_err(|e| fail(StatusCode::CONFLICT, e))
    }
    .await;
    log_act(caller, &s, &what, &r);
    r?;
    Ok(json!({ "ok": true }))
}

/// `keys`: manda pulsaciones (teclas con nombre y trozos de texto, ver `prompt::key_steps`) a la
/// terminal de una sesión. Solo una privilegiada; antes de cada paso, que se vea la caja de
/// Claude o un menú suyo y no la pregunta de confiar en la carpeta (`prompt::ready_for_keys`).
async fn tool_keys(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let raw = args.clone();
    let a: KeysArgs = args_of(args)?;
    // Todo comprobado antes de mandar nada (y de apuntar los nombres en el registro).
    let steps = prompt::key_steps(&a.keys).map_err(bad_request)?;
    let id = match place(me, caller, &a.session)? {
        Where::Here(id) => id,
        Where::There { machine, id } => {
            privileged_only(caller, Act::Keys)?;
            return forward(st, me, caller, &machine, "keys", with_session(raw, id)).await;
        }
    };
    let s = session_here(st, id).await?;
    let what = format!("pulsa {}", prompt::keys_summary(&a.keys));
    let r = async {
        may_act(me, caller, &s, Act::Keys)?;
        let _one = st.turn(&s.id).await;
        let mut scr = screen_here(st, &s.id).await?;
        let holder = launch::holder_pid(&st.paths, &s.id);
        let mut seen = st.acts.box_seen(&s.id, holder);
        let r = prompt::press(&mut scr, &steps, &mut seen).await;
        if seen {
            st.acts.saw_box(&s.id, holder);
        }
        r.map_err(not_ready)
    }
    .await;
    log_act(caller, &s, &what, &r);
    r?;
    Ok(json!({ "ok": true }))
}

async fn tool_close(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let raw = args.clone();
    let a: SessionArg = args_of(args)?;
    let id = match place(me, caller, &a.session)? {
        Where::Here(id) => id,
        Where::There { machine, id } => {
            return forward(st, me, caller, &machine, "close", with_session(raw, id)).await;
        }
    };
    let s = session_here(st, id).await?;
    if !caller.owns(me, s.opened_by.as_deref()) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "solo puedes cerrar las sesiones que abriste",
        ));
    }
    let warnings = server::delete_session(st, &s.id)
        .await
        .map_err(Fail::from)?;
    Ok(server::warned(json!({ "ok": true }), &warnings))
}

/// `rename`: cambia el nombre de nido de una sesión (el de `sessions`, la web y la app), como
/// `PATCH /api/v1/sessions/{id}` (`server::update_session`, que publica la vista de las
/// sesiones). Sin `session`, o con la suya, la que llama; las de otro equipo, en su equipo, que
/// mira si puede (`may_rename`). Devuelve `{session, name}`.
async fn tool_rename(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let a: RenameArgs = args_of(args)?;
    // Vacía, como no dada: el MCP deja pasar los opcionales vacíos.
    let session = a
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let at = match session {
        Some(s) => place(me, caller, s)?,
        None if caller.local => Where::Here(&caller.id),
        None => return Err(bad_request("falta session".into())),
    };
    let id = match at {
        Where::Here(id) => id,
        Where::There { machine, id } => {
            let args = json!({ "session": id, "name": a.name });
            return forward(st, me, caller, &machine, "rename", args)
                .await
                .map_err(|f| {
                    if predates_rename(&f) {
                        fail(
                            StatusCode::NOT_IMPLEMENTED,
                            "ese equipo no sabe renombrar sesiones (su nido es anterior)",
                        )
                    } else {
                        f
                    }
                });
        }
    };
    // La que llama puede no ser de Claude; las demás, como en las otras herramientas.
    let s = if caller.local && id == caller.id {
        st.registry
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| fail(StatusCode::NOT_FOUND, "no existe esa sesión"))?
    } else {
        session_here(st, id).await?
    };
    let name = a.name.trim().to_owned();
    let what = format!("renombra a «{}»", loggable(&name));
    let r = async {
        may_rename(me, caller, &s)?;
        let req = server::UpdateRequest {
            name: Some(name),
            ..Default::default()
        };
        Ok::<_, Fail>(server::update_session(st, &s.id, req).await?)
    }
    .await;
    // Lo que hace sobre otra, al registro, como `answer` o `keys`.
    if !(caller.local && s.id == caller.id) {
        log_act(caller, &s, &what, &r);
    }
    let renamed = r?;
    Ok(json!({ "session": me.shown(&renamed.id), "name": renamed.name }))
}

/// El otro equipo no sabe de `rename`: su nido es de antes. Lo dice `peer_call` (no está en sus
/// `PEER_TOOLS`) o, si no, `run_tool` (no la conoce).
fn predates_rename(f: &Fail) -> bool {
    f.1 == "«rename» no se puede pedir desde otro equipo"
        || f.1 == "no hay ninguna herramienta \"rename\""
}

/// `start`: arranca una sesión de Claude parada de cualquier equipo del grupo, retomando su
/// conversación (como «Arrancar» en la web; recibe los mensajes que tuviera en cola). Espera a
/// que esté en marcha y devuelve su estado. Pasa por el permiso de Claude.
async fn tool_start(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let raw = args.clone();
    let a: SessionArg = args_of(args)?;
    let id = match place(me, caller, &a.session)? {
        Where::Here(id) => id,
        Where::There { machine, id } => {
            return forward(st, me, caller, &machine, "start", with_session(raw, id)).await;
        }
    };
    let s = session_here(st, id).await?;
    let was_alive = launch::is_alive(&st.paths, &s.id);
    if !was_alive {
        match server::start_session(st, &s.id).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(fail(
                    StatusCode::GATEWAY_TIMEOUT,
                    "la sesión no llegó a arrancar",
                ));
            }
            // Ya dice qué pasó: «no se pudo arrancar: …» o «la sesión no arrancó: …».
            Err(e) => return Err(fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
        }
    }
    let state = match view(st, &s.id).await {
        Some(v) => status_of(st, &v).await.0,
        None => Status::Stopped,
    };
    let mut out = json!({ "state": state });
    if was_alive {
        out["note"] = i18n::tr("ya estaba en marcha").into();
    }
    Ok(out)
}

/// Si se puede parar una sesión en este estado: trabajando, con una pregunta pendiente o con
/// subagentes u órdenes en segundo plano (que se perderían), solo con `force`.
fn may_stop(state: Status, background: bool, force: bool) -> Result<(), Fail> {
    if force {
        return Ok(());
    }
    if matches!(state, Status::Working | Status::Question) {
        return Err(fail(
            StatusCode::CONFLICT,
            "está trabajando (o tiene una pregunta pendiente): para pararla igualmente, force: true",
        ));
    }
    if background {
        return Err(fail(
            StatusCode::CONFLICT,
            "tiene subagentes u órdenes en segundo plano: para pararla igualmente, force: true",
        ));
    }
    Ok(())
}

/// Si la sesión tiene subagentes u órdenes en segundo plano, según su pantalla (al día cada
/// pocos segundos: ver `server::spawn_background`).
fn has_background(bg: Option<&Value>) -> bool {
    let Some(bg) = bg else {
        return false;
    };
    let agents = bg["agents"].as_array().is_some_and(|a| !a.is_empty());
    agents || bg["shells"].as_u64().is_some_and(|n| n > 0)
}

/// `stop`: para una sesión de Claude de cualquier equipo del grupo (la conversación se conserva;
/// se retoma con `start`). Pasa por el permiso de Claude: no va en `--allowedTools`.
async fn tool_stop(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let raw = args.clone();
    let a: StopArgs = args_of(args)?;
    let id = match place(me, caller, &a.session)? {
        Where::Here(id) => id,
        Where::There { machine, id } => {
            return forward(st, me, caller, &machine, "stop", with_session(raw, id)).await;
        }
    };
    if caller.local && id == caller.id {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "una sesión no puede pararse a sí misma",
        ));
    }
    let s = session_here(st, id).await?;
    let (state, background) = match view(st, &s.id).await {
        Some(v) => {
            let bg = v.claude.as_ref().and_then(|c| c.background.as_ref());
            (status_of(st, &v).await.0, has_background(bg))
        }
        None => (Status::Stopped, false),
    };
    if state == Status::Stopped {
        // Se apunta que se queda parada: la que salió sola volvería a arrancar con el equipo.
        // Y se para igual, por si su guardián quedó a medio arrancar (`launch::stop` no manda
        // nada a un pidfile viejo cuyo número es ya de otro proceso).
        let warnings = server::stop_session(st, &s.id).await;
        return Ok(server::warned(
            json!({ "state": Status::Stopped, "note": i18n::tr("ya estaba parada") }),
            &warnings,
        ));
    }
    may_stop(state, background, a.force)?;
    let warnings = server::stop_session(st, &s.id).await;
    Ok(server::warned(
        json!({ "state": Status::Stopped }),
        &warnings,
    ))
}

/// Solo desde una sesión de aquí: no está entre las de `PEER_TOOLS`.
async fn tool_alert(st: &Arc<AppState>, caller: &Session, args: Value) -> Reply {
    let a: AlertArgs = args_of(args)?;
    let Some(text) = server::alert_text(&a.text) else {
        return Err(fail(StatusCode::BAD_REQUEST, "la alerta no tiene texto"));
    };
    let urgency = server::Urgency::of_json(a.urgency.as_ref())
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    st.session_alert(&caller.id, &text, urgency)
        .await
        .map_err(Fail::from)?;
    Ok(json!({ "ok": true }))
}

// ---------- El plan ----------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanGetArgs {
    #[serde(default)]
    session: Option<String>,
}

/// Un error de `Plans`: no poder escribir en el disco es de nido (500); lo demás, de lo que se
/// mandó (400).
fn plan_fail(e: String) -> Fail {
    let code = if e.starts_with("no se pudo ") {
        StatusCode::INTERNAL_SERVER_ERROR
    } else if e == plan::GONE {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    };
    Fail(code, e)
}

/// `f` con los planes, fuera del hilo de tokio: leer y escribir (con `sync_all`) va al disco.
async fn with_plans<T: Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&plan::Plans) -> Result<T, String> + Send + 'static,
) -> Result<T, Fail> {
    let plans = st.plans.clone();
    tokio::task::spawn_blocking(move || f(&plans))
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(plan_fail)
}

/// Lo que devuelven `plan_set` y `plan_task`: el progreso, también como texto («3/12»).
fn progress_reply(p: plan::Progress) -> Reply {
    let mut out = to_json(&p)?;
    out["ok"] = true.into();
    out["progress"] = p.text().into();
    Ok(out)
}

/// Solo desde una sesión de aquí y en su plan: no está entre las de `PEER_TOOLS`.
async fn tool_plan_set(st: &Arc<AppState>, caller: &Session, args: Value) -> Reply {
    let a: plan::SetArgs = args_of(args)?;
    let id = caller.id.clone();
    let p = with_plans(st, move |plans| plans.set(&id, a, now_ms())).await?;
    server::plan_changed(st, &caller.id);
    progress_reply(p)
}

/// Como `plan_set`.
async fn tool_plan_task(st: &Arc<AppState>, caller: &Session, args: Value) -> Reply {
    let a: plan::TaskArgs = args_of(args)?;
    let id = caller.id.clone();
    let p = with_plans(st, move |plans| plans.update_task(&id, a, now_ms())).await?;
    server::plan_changed(st, &caller.id);
    progress_reply(p)
}

/// Como `plan_set`.
async fn tool_plan_clear(st: &Arc<AppState>, caller: &Session, args: Value) -> Reply {
    let NoArgs {} = args_of(args)?;
    let id = caller.id.clone();
    with_plans(st, move |plans| plans.clear(&id)).await?;
    server::plan_changed(st, &caller.id);
    Ok(json!({ "ok": true }))
}

/// El plan de quien llama o, con `session`, el de otra sesión (solo leerlo), de aquí o de otro
/// equipo. La que llama desde otro equipo no tiene plan aquí: tiene que dar `session`.
async fn tool_plan_get(st: &AppState, me: &Machine, caller: &Caller, args: Value) -> Reply {
    let a: PlanGetArgs = args_of(args)?;
    // Vacía, como no dada: el MCP deja pasar los opcionales vacíos.
    let session = a
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let at = match session {
        Some(s) => place(me, caller, s)?,
        None if caller.local => Where::Here(&caller.id),
        None => return Err(bad_request("falta session".into())),
    };
    match at {
        Where::Here(id) => plan_here(st, id).await,
        Where::There { machine, id } => {
            let args = json!({ "session": id });
            forward(st, me, caller, &machine, "plan_get", args)
                .await
                .map_err(|f| {
                    if predates_plans(&f) {
                        fail(
                            StatusCode::NOT_IMPLEMENTED,
                            "ese equipo no tiene planes (su nido es anterior)",
                        )
                    } else {
                        f
                    }
                })
        }
    }
}

/// El otro equipo no sabe de `plan_get`: su nido es de antes de los planes. Lo dice `peer_call`
/// (no está en sus `PEER_TOOLS`) o, si no, `run_tool` (no la conoce).
fn predates_plans(f: &Fail) -> bool {
    f.1 == "«plan_get» no se puede pedir desde otro equipo"
        || f.1 == "no hay ninguna herramienta \"plan_get\""
}

/// El plan de la sesión `id` de aquí: `{plan: null}` o `{plan, progress}`.
async fn plan_here(st: &AppState, id: &str) -> Reply {
    // A `Plans` solo va un id del registro: es el nombre de una carpeta.
    let id = st
        .registry
        .lock()
        .await
        .get(id)
        .map(|s| s.id.clone())
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "no existe esa sesión"))?;
    let plan = with_plans(st, move |plans| Ok(plans.get(&id))).await?;
    Ok(match plan {
        Some(p) => json!({ "plan": p, "progress": p.progress().text() }),
        None => json!({ "plan": null }),
    })
}

// ---------- La sesión madre ----------

/// Si vive la sesión madre (de otro equipo) de una abierta con `open`, por su dirección, y
/// cuándo se preguntó; se recuerda `ttl()` (`PARENT_TTL`, o lo que pongan las pruebas).
pub struct Parents {
    map: std::sync::Mutex<HashMap<String, (Instant, bool)>>,
    ttl_ms: std::sync::atomic::AtomicU64,
}

impl Default for Parents {
    fn default() -> Self {
        Self {
            map: Default::default(),
            ttl_ms: (PARENT_TTL.as_millis() as u64).into(),
        }
    }
}

impl Parents {
    /// Cuánto se recuerda, y cada cuánto se vuelve a mirar un aviso que se calló por ella.
    pub fn ttl(&self) -> Duration {
        Duration::from_millis(self.ttl_ms.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Para las pruebas.
    pub fn set_ttl(&self, d: Duration) {
        let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        self.ttl_ms.store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    fn get(&self, by: &str, now: Instant) -> Option<bool> {
        let ttl = self.ttl();
        self.map
            .lock()
            .expect("madres")
            .get(by)
            .filter(|(t, _)| now.saturating_duration_since(*t) < ttl)
            .map(|(_, alive)| *alive)
    }

    fn put(&self, by: &str, alive: bool, now: Instant) {
        let ttl = self.ttl();
        let mut m = self.map.lock().expect("madres");
        m.retain(|_, (t, _)| now.saturating_duration_since(*t) < ttl);
        m.insert(by.to_owned(), (now, alive));
    }
}

/// ¿Vive la sesión que abrió con `open` a la sesión `child` (`by`, su `opened_by`)? Lo que
/// avisaría de la hija es para ella mientras viva. Vive si no está parada (`status`), sea o no de
/// Claude, aquí o en otro equipo: la de aquí se mira aquí; a la de otro equipo se le pide su
/// `status` (`FAN_OUT` como mucho, y se recuerda `Parents::ttl`, salvo con `fresh`). Sin
/// respuesta, con un error o de un equipo que ya no está en el grupo, no vive.
pub async fn parent_alive(
    st: &AppState,
    by: &str,
    child: &str,
    child_name: &str,
    fresh: bool,
) -> bool {
    let by = by.trim();
    let me = Machine::of(st);
    if let Some(id) = here(&me, by) {
        return alive_state(status_here(st, id, None).await.map(|s| s.state));
    }
    let Some((machine, id)) = by.rsplit_once('/') else {
        return false;
    };
    let Some(m) = me.others.iter().find(|m| m.id == machine.trim()) else {
        return false;
    };
    if !fresh && let Some(alive) = st.mcp_parents.get(by, Instant::now()) {
        return alive;
    }
    let ask = st.peer_member(
        m,
        "status",
        json!({ "session": id.trim(), "caller": { "id": child, "name": child_name } }),
    );
    let state = match tokio::time::timeout(FAN_OUT, ask).await {
        Ok(Ok(v)) => serde_json::from_value::<Seen>(v)
            .map(|s| s.state)
            .map_err(|e| fail(StatusCode::BAD_GATEWAY, e.to_string())),
        Ok(Err(e)) => Err(peer_fail(e)),
        Err(_) => Err(fail(StatusCode::GATEWAY_TIMEOUT, "")),
    };
    let alive = alive_state(state);
    st.mcp_parents.put(by, alive, Instant::now());
    alive
}

/// La regla de `parent_alive`, la misma aquí y en otro equipo.
fn alive_state(state: Result<Status, Fail>) -> bool {
    state.is_ok_and(|s| s != Status::Stopped)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// El aviso del clasificador del modo auto (con sus opciones numeradas) no es una pregunta
    /// en una sesión de utebo/ia; en las demás, se ve como cualquier menú.
    #[test]
    fn the_classifier_notice_is_no_question_in_utebo_sessions() {
        let notice = " Auto mode\n\n We're changing auto mode to no longer charge for classifier \
                      requests in Claude Code.\n However, this session isn't eligible, so auto \
                      mode will keep sending classifier requests.\n\n ❯ 1. Continue\n   2. \
                      Cancel\n\n Enter to continue · Esc to cancel\n";
        assert!(prompt::classifier_notice(notice));
        assert!(question(false, notice).is_some());
        assert!(question(true, notice).is_none());
        // Un permiso de verdad, en las dos.
        let path = format!("{}/tests/pantallas/permiso.txt", env!("CARGO_MANIFEST_DIR"));
        let permiso = std::fs::read_to_string(path).unwrap();
        assert!(question(false, &permiso).is_some());
        assert!(question(true, &permiso).is_some());
    }

    #[test]
    fn since_is_when_it_started_or_when_it_stopped() {
        let t = UNIX_EPOCH + Duration::from_millis(5_000);
        // En marcha: cuando arrancó su guardián (lo que haya en `stopped` es de antes).
        assert_eq!(since(true, Some(t), 9_000), Some(5_000));
        assert_eq!(since(true, None, 9_000), None);
        // Parada: cuando nido la vio pararse; si no se sabe, nada.
        assert_eq!(since(false, Some(t), 9_000), Some(9_000));
        assert_eq!(since(false, Some(t), 0), None);
    }

    #[test]
    fn stop_refuses_a_busy_session_unless_forced() {
        for busy in [Status::Working, Status::Question] {
            let e = may_stop(busy, false, false).unwrap_err();
            assert_eq!(e.0, StatusCode::CONFLICT);
            assert!(e.1.starts_with("está trabajando"), "{}", e.1);
            assert!(may_stop(busy, true, true).is_ok());
        }
        assert!(may_stop(Status::Idle, false, false).is_ok());
        assert!(may_stop(Status::Stopped, false, false).is_ok());
        // Esperando, pero con algo en segundo plano que se perdería.
        let e = may_stop(Status::Idle, true, false).unwrap_err();
        assert_eq!(e.0, StatusCode::CONFLICT);
        assert!(e.1.starts_with("tiene subagentes"), "{}", e.1);
        assert!(may_stop(Status::Idle, true, true).is_ok());
    }

    #[test]
    fn background_work_is_subagents_or_shells() {
        let bg = |v: Value| has_background(Some(&v));
        assert!(!has_background(None));
        assert!(!bg(json!({"agents": [], "shells": 0})));
        assert!(bg(json!({"agents": [], "shells": 1})));
        assert!(bg(json!({"agents": [{"kind": "Explore"}], "shells": 0})));
    }

    #[test]
    fn the_delivery_clock_runs_only_with_claude_idle() {
        let view = |alive: bool, status: Option<&str>| SessionView {
            id: "s".into(),
            name: "s".into(),
            cwd: "/tmp".into(),
            argv: vec!["claude".into()],
            autostart: false,
            created: 0,
            stopped: 0,
            alive,
            claude: Some(crate::server::ClaudeView {
                background: None,
                session_id: "c".into(),
                running: true,
                status: status.map(str::to_owned),
                title: None,
                account: None,
                model: None,
                models: vec![],
                trusting: false,
            }),
            folder: None,
            unread: false,
            opened_by: None,
            alerts: vec![],
            privileged: false,
            items_rev: 0,
            secret: None,
            browser_secret: None,
            plan: None,
            pending: 0,
            provider: None,
        };
        let secs = Duration::from_secs;
        let quiet = (secs(5), secs(90));
        let runs =
            |v: SessionView, silent: Option<u64>| clock_runs(Some(&v), silent.map(secs), quiet);
        // Quieta y sin escribir en un rato; o sin transcripción (no está escribiendo).
        assert!(runs(view(true, Some("idle")), Some(5)));
        assert!(runs(view(true, Some("idle")), None));
        assert!(!runs(view(true, Some("idle")), Some(4)), "aún escribe");
        // Trabajando, o con un permiso o una pregunta en pantalla: Claude lo guarda para luego.
        assert!(!runs(view(true, Some("busy")), Some(500)));
        assert!(!runs(view(true, Some("waiting")), None));
        // Sin saber su estado: solo tras mucho más rato sin escribir (o sin transcripción).
        assert!(!runs(view(true, None), Some(60)));
        assert!(runs(view(true, None), Some(90)));
        assert!(runs(view(true, None), None));
        let mut unseen = view(true, None);
        unseen.claude = None;
        assert!(!runs(unseen.clone(), Some(60)));
        assert!(runs(unseen, None));
        // Parada, o aún sin ver por el escáner: no.
        assert!(!runs(view(false, Some("idle")), None));
        assert!(!clock_runs(None, None, quiet));
    }

    fn me(key: Option<&str>) -> Machine {
        Machine {
            name: "Portatil".into(),
            key: key.map(str::to_owned),
            others: vec![],
        }
    }

    fn member(id: &str, name: &str) -> Member {
        Member {
            id: id.into(),
            key: format!("clave-{id}"),
            name: name.into(),
            at: 0,
            removed: false,
        }
    }

    /// Este equipo con otros en el grupo (id, nombre).
    fn grouped(key: Option<&str>, others: &[(&str, &str)]) -> Machine {
        Machine {
            others: others.iter().map(|(i, n)| member(i, n)).collect(),
            ..me(key)
        }
    }

    fn here_of<'a>(m: &Machine, a: &'a str) -> &'a str {
        match locate(m, a).unwrap() {
            Where::Here(id) => id,
            w => panic!("{a}: {w:?}"),
        }
    }

    fn there_of(m: &Machine, a: &str) -> (String, String) {
        match locate(m, a).unwrap() {
            Where::There { machine, id } => (machine.id, id.to_owned()),
            w => panic!("{a}: {w:?}"),
        }
    }

    #[test]
    fn addresses() {
        let m = grouped(Some("k123"), &[("mac-id", "Mac")]);
        assert_eq!(here_of(&m, "ab12cd34"), "ab12cd34");
        assert_eq!(here_of(&m, "Portatil/ab12cd34"), "ab12cd34");
        assert_eq!(here_of(&m, "PORTATIL/ab12cd34"), "ab12cd34");
        assert_eq!(here_of(&m, "k123/ab12cd34"), "ab12cd34");
        assert_eq!(here_of(&m, " Portatil/ab12cd34 "), "ab12cd34");
        // Otro del grupo, por su nombre (sin mirar mayúsculas) o por su id.
        for a in [
            "Mac/ab12cd34",
            "mac/ab12cd34",
            "mac-id/ab12cd34",
            " Mac/ab12cd34 ",
        ] {
            assert_eq!(there_of(&m, a), ("mac-id".into(), "ab12cd34".into()), "{a}");
        }
        // Uno que no es del grupo: 404. El id en el hub tal cual: otro id no es este.
        for a in ["Sobremesa/ab12cd34", "K123/ab12cd34", "MAC-ID/ab"] {
            let e = locate(&m, a).unwrap_err();
            assert_eq!(e.0, StatusCode::NOT_FOUND, "{a}");
        }
        assert_eq!(
            locate(&m, "Sobremesa/x").unwrap_err().1,
            "«Sobremesa» no es ningún equipo del grupo"
        );
        // Sin conexión con el hub, este solo por el nombre.
        assert!(locate(&me(None), "k123/ab12cd34").is_err());
        assert_eq!(here_of(&me(None), "portatil/ab"), "ab");
    }

    #[test]
    fn machine_labels_are_the_name_unless_it_is_repeated() {
        // Nombres distintos: cada uno por su nombre.
        let m = grouped(Some("k123"), &[("mac-id", "Mac"), ("win-id", "Sobremesa")]);
        assert_eq!(m.label(), "Portatil");
        assert_eq!(m.shown("ab"), "Portatil/ab");
        assert_eq!(m.label_of(&m.others[0]), "Mac");
        // WSL toma el nombre del Windows en que corre: los dos, por su id (sin mirar mayúsculas).
        let m = grouped(Some("k123"), &[("mac-id", "Mac"), ("win-id", "portatil")]);
        assert_eq!(m.label(), "k123");
        assert_eq!(m.shown("ab"), "k123/ab");
        assert_eq!(m.label_of(&m.others[1]), "win-id");
        assert_eq!(m.label_of(&m.others[0]), "Mac");
        // Dos de los otros con el mismo nombre; este sin hub sigue con el suyo.
        let m = grouped(None, &[("a-id", "Gemelo"), ("b-id", "gemelo")]);
        assert_eq!(m.label(), "Portatil");
        assert_eq!(m.label_of(&m.others[0]), "a-id");
        assert_eq!(m.label_of(&m.others[1]), "b-id");
        // Sin nombre, su id; el nombre, limpio.
        let m = grouped(Some("k"), &[("x-id", " \u{7} "), ("y-id", " Mac\u{7} ")]);
        assert_eq!(m.label_of(&m.others[0]), "x-id");
        assert_eq!(m.label_of(&m.others[1]), "Mac");
        assert_eq!(Machine::name_of(&m.others[0]), "x-id");
    }

    #[test]
    fn a_name_that_is_a_hub_id_is_taken() {
        // Otro equipo se llama como el id de este: su nombre no vale de etiqueta.
        let m = grouped(Some("k123"), &[("mac-id", "k123"), ("win-id", "Sobremesa")]);
        assert_eq!(m.label_of(&m.others[0]), "mac-id");
        assert_eq!(m.label_of(&m.others[1]), "Sobremesa");
        assert_eq!(m.label(), "Portatil");
        // Ni como el id de otro del grupo.
        let m = grouped(
            Some("k123"),
            &[("mac-id", "win-id"), ("win-id", "Sobremesa")],
        );
        assert_eq!(m.label_of(&m.others[0]), "mac-id");
        // Ni este, si su nombre es el id de otro.
        let m = grouped(Some("k123"), &[("Portatil", "Mac")]);
        assert_eq!(m.label(), "k123");
        // Las etiquetas llevan siempre al equipo que nombran.
        for m in [
            grouped(Some("k123"), &[("mac-id", "k123"), ("win-id", "Sobremesa")]),
            grouped(
                Some("k123"),
                &[("mac-id", "win-id"), ("win-id", "Sobremesa")],
            ),
            grouped(Some("k123"), &[("Portatil", "Mac")]),
        ] {
            assert_eq!(here_of(&m, &m.shown("ab")), "ab", "{m:?}");
            for o in &m.others {
                let a = format!("{}/ab", m.label_of(o));
                assert_eq!(there_of(&m, &a).0, o.id, "{a}");
            }
        }
    }

    #[test]
    fn locate_by_label_name_or_id_and_ambiguous_names() {
        let m = grouped(Some("k123"), &[("win-id", "Portatil"), ("mac-id", "Mac")]);
        // Este y el Windows se llaman igual: por el nombre no, por el id (o la etiqueta) sí.
        for a in ["Portatil/ab", "portatil/ab"] {
            let e = locate(&m, a).unwrap_err();
            assert_eq!(e.0, StatusCode::BAD_REQUEST, "{a}");
        }
        assert_eq!(
            locate(&m, "Portatil/ab").unwrap_err().1,
            "hay varios equipos «Portatil» en el grupo: usa su id"
        );
        assert_eq!(here_of(&m, &format!("{}/ab", m.label())), "ab");
        assert_eq!(here_of(&m, "k123/ab"), "ab");
        assert_eq!(there_of(&m, "win-id/ab"), ("win-id".into(), "ab".into()));
        let win = m.label_of(&m.others[0]);
        assert_eq!(there_of(&m, &format!("{win}/ab")).0, "win-id");
        assert_eq!(there_of(&m, "MAC/ab").0, "mac-id");
        // Solo el id, siempre de aquí.
        assert_eq!(here_of(&m, "ab"), "ab");
        // Un id que es justo lo pedido gana a los nombres.
        let m = grouped(Some("k"), &[("Gemelo", "Otro"), ("g2", "gemelo")]);
        assert_eq!(there_of(&m, "Gemelo/ab").0, "Gemelo");
        assert_eq!(there_of(&m, "gemelo/ab").0, "g2");
        // `find`, igual: el equipo de `open`.
        let m = grouped(Some("k123"), &[("win-id", "Portatil"), ("mac-id", "Mac")]);
        assert_eq!(m.find("k123").unwrap(), None);
        assert_eq!(
            m.find("mac").unwrap().map(|x| x.id.as_str()),
            Some("mac-id")
        );
        assert_eq!(m.find("portatil").unwrap_err().0, StatusCode::BAD_REQUEST);
        assert_eq!(m.find("Nadie").unwrap_err().0, StatusCode::NOT_FOUND);
        assert_eq!(me(None).find("PORTATIL").unwrap(), None);
    }

    #[test]
    fn canonical_address_is_the_hub_id_or_the_name() {
        assert_eq!(me(Some("k123")).address("ab"), "k123/ab");
        assert_eq!(me(None).address("ab"), "Portatil/ab");
    }

    #[test]
    fn opened_by_compares_addresses() {
        // Aunque otro equipo se llame igual: la dirección canónica va por el id.
        let m = grouped(Some("k123"), &[("win-id", "Portatil")]);
        assert!(opened_by(&m, Some("k123/padre"), "padre"));
        // Apuntada sin conexión con el hub (por el nombre): sigue siendo suya.
        assert!(opened_by(&m, Some("Portatil/padre"), "padre"));
        assert!(!opened_by(&m, Some("k123/otra"), "padre"));
        assert!(!opened_by(&m, Some("Sobremesa/padre"), "padre"));
        assert!(!opened_by(&m, None, "padre"));
    }

    fn mac() -> crate::group::Member {
        crate::group::Member {
            id: "mac-id".into(),
            key: "clave".into(),
            name: "Mac".into(),
            at: 0,
            removed: false,
        }
    }

    /// Otro equipo no puede pedir secretos aquí ni mandar nada en nombre de una sesión.
    #[tokio::test]
    async fn other_machines_cannot_ask_for_secrets_or_send_things() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let paths = crate::launch::Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, crate::launch::Launcher::Detached, None, true).unwrap();
        let caller = json!({"id": "aaaa1111", "name": "padre"});
        for (tool, args) in [
            (
                "secret",
                json!({"name": "tok", "reason": "x", "caller": caller}),
            ),
            ("clipboard", json!({"text": "x", "caller": caller})),
            ("send_file", json!({"path": "/etc/hosts", "caller": caller})),
            ("alert", json!({"text": "x", "caller": caller})),
        ] {
            assert_eq!(
                peer_call(&st, &mac(), tool, args).await,
                Err((400, format!("«{tool}» no se puede pedir desde otro equipo"))),
                "{tool}"
            );
        }
        assert!(st.outbox.list("aaaa1111").is_empty());
        assert!(st.asks.view_for("aaaa1111").is_none());
    }

    // ---------- El plan ----------

    /// Un nido de prueba en `dir` con una sesión de Claude «api» (parada).
    async fn with_plan_session(dir: &Path) -> (Arc<AppState>, Session) {
        let paths = crate::launch::Paths {
            runtime: dir.join("run"),
            data: dir.join("data"),
            state: dir.join("state"),
            config: dir.join("config"),
            home: dir.to_owned(),
            server: None,
        };
        let st = AppState::new(paths, crate::launch::Launcher::Detached, None, true).unwrap();
        let s = Session {
            id: new_id(),
            name: "api".into(),
            cwd: dir.to_owned(),
            argv: vec!["claude".into()],
            env: vec![],
            autostart: false,
            created: 0,
            claude: Some(ClaudeLink {
                session_id: "conv".into(),
                config_dir: Some(dir.join("claude")),
                account: None,
                inside_shell: false,
            }),
            folder: None,
            finished: 0,
            stopped: 0,
            seen: 0,
            opened_by: None,
            alerts: vec![],
            provider: None,
            privileged: false,
            browser: None,
        };
        let s = st.registry.lock().await.add(s).unwrap();
        (st, s)
    }

    fn two_tasks() -> Value {
        json!({"title": "Migrar", "phases": [{"id": "f1", "name": "Uno", "tasks": [
            {"id": "t1", "name": "Leer", "status": "done"},
            {"id": "t2", "name": "Escribir"}]}]})
    }

    /// `plan_set`, `plan_task`, `plan_get` y `plan_clear` en el plan de quien llama, con sus
    /// errores; y `sessions` dice cuánto lleva cada una.
    #[tokio::test]
    async fn the_plan_tools() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (st, s) = with_plan_session(tmp.path()).await;
        let me = Machine::of(&st);
        let caller = Caller::local(&me, &s.id, &s.name);
        let get = |args: Value| tool_plan_get(&st, &me, &caller, args);

        // Sin plan.
        assert_eq!(get(json!({})).await.unwrap(), json!({"plan": null}));
        let e = tool_plan_task(&st, &s, json!({"id": "t1", "status": "done"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.0, e.1.as_str()),
            (StatusCode::BAD_REQUEST, "esta sesión no tiene plan")
        );
        let list = tool_sessions(&st, &me, &caller, json!({})).await.unwrap();
        assert!(list["sessions"][0].get("plan").is_none(), "{list}");

        let r = tool_plan_set(&st, &s, two_tasks()).await.unwrap();
        assert_eq!(
            r,
            json!({"ok": true, "progress": "1/2", "done": 1, "total": 2, "active": 0,
                "blocked": 0, "failed": 0})
        );
        let r = tool_plan_task(
            &st,
            &s,
            json!({"id": "t2", "status": "in_progress", "note": "a medias"}),
        )
        .await
        .unwrap();
        assert_eq!((&r["progress"], &r["active"]), (&json!("1/2"), &json!(1)));

        // El plan, con sus horas: el de quien llama, sin `session` o con la suya.
        let r = get(json!({})).await.unwrap();
        assert_eq!(r["progress"], "1/2");
        assert_eq!(r["plan"]["title"], "Migrar");
        assert!(r["plan"]["updated"].as_u64().unwrap() > 0);
        let t2 = &r["plan"]["phases"][0]["tasks"][1];
        assert_eq!(
            (&t2["status"], &t2["note"]),
            (&json!("in_progress"), &json!("a medias"))
        );
        assert!(t2["started"].as_u64().unwrap() > 0, "{r}");
        assert_eq!(get(json!({"session": s.id})).await.unwrap(), r);
        // Vacía es como no darla (el MCP deja pasar los opcionales vacíos).
        assert_eq!(get(json!({"session": " "})).await.unwrap(), r);

        // `sessions` dice cuánto lleva.
        let list = tool_sessions(&st, &me, &caller, json!({})).await.unwrap();
        assert_eq!(list["sessions"][0]["plan"], "1/2", "{list}");

        // Errores: de forma (serde), de lo que se manda, y una sesión que no existe (ni por el
        // nombre de una carpeta).
        let e = tool_plan_set(&st, &s, json!({"phases": "f1"}))
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::BAD_REQUEST);
        assert!(e.1.starts_with("argumentos no válidos: "), "{}", e.1);
        let e = tool_plan_set(&st, &s, json!({"phases": [{"id": "f 1", "name": "x"}]}))
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::BAD_REQUEST);
        assert!(e.1.starts_with("id no válido \"f 1\""), "{}", e.1);
        let e = tool_plan_task(&st, &s, json!({"id": "t9", "status": "done"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.0, e.1.as_str()),
            (
                StatusCode::BAD_REQUEST,
                "no hay ninguna tarea \"t9\"; las que hay: t1, t2"
            )
        );
        let e = tool_plan_task(&st, &s, json!({"id": "t2", "status": "hecho"}))
            .await
            .unwrap_err();
        assert!(e.1.starts_with("estado desconocido \"hecho\""), "{}", e.1);
        for bad in ["nadie", "..", "."] {
            let e = get(json!({"session": bad})).await.unwrap_err();
            assert_eq!(
                (e.0, e.1.as_str()),
                (StatusCode::NOT_FOUND, "no existe esa sesión"),
                "{bad}"
            );
        }
        // Con los errores, el plan quedó como estaba.
        assert_eq!(get(json!({})).await.unwrap()["progress"], "1/2");

        // Fuera: ya no hay plan, ni en `sessions`.
        assert_eq!(
            tool_plan_clear(&st, &s, json!({})).await.unwrap(),
            json!({"ok": true})
        );
        assert_eq!(get(json!({})).await.unwrap(), json!({"plan": null}));
        assert!(!st.paths.session_state(&s.id).join("plan.json").exists());
        let list = tool_sessions(&st, &me, &caller, json!({})).await.unwrap();
        assert!(list["sessions"][0].get("plan").is_none(), "{list}");
        // Otra vez: no pasa nada.
        assert!(tool_plan_clear(&st, &s, json!({})).await.is_ok());
        let e = tool_plan_clear(&st, &s, json!({"x": 1})).await.unwrap_err();
        assert_eq!(e.0, StatusCode::BAD_REQUEST);
    }

    /// Desde otro equipo, `plan_get` lee el plan de una sesión de aquí (hace falta `session`: la
    /// que llama no es de aquí); los demás `plan_*`, no.
    #[tokio::test]
    async fn plan_get_from_another_machine() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (st, s) = with_plan_session(tmp.path()).await;
        tool_plan_set(&st, &s, two_tasks()).await.unwrap();
        let caller = json!({"id": "aaaa1111", "name": "padre"});
        assert_eq!(
            peer_call(&st, &mac(), "plan_get", json!({"caller": caller})).await,
            Err((400, "falta session".to_owned()))
        );
        let r = peer_call(
            &st,
            &mac(),
            "plan_get",
            json!({"session": s.id, "caller": caller}),
        )
        .await
        .unwrap();
        assert_eq!(r["progress"], "1/2");
        assert_eq!(r["plan"]["phases"][0]["tasks"][0]["id"], "t1");
        for tool in ["plan_set", "plan_task", "plan_clear"] {
            assert_eq!(
                peer_call(&st, &mac(), tool, json!({"caller": caller})).await,
                Err((400, format!("«{tool}» no se puede pedir desde otro equipo"))),
                "{tool}"
            );
        }
        assert!(PEER_TOOLS.contains(&"plan_get"));
    }

    /// `plan_get` de una sesión de otro equipo se le pide a ese equipo; si su nido es de antes
    /// de los planes, se dice así.
    #[tokio::test]
    async fn plan_get_of_another_machine() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (st, s) = with_plan_session(tmp.path()).await;
        st.group.add_member("lejano-id", "bWFj", "Lejano");
        type Asked = Arc<std::sync::Mutex<Vec<(String, Value)>>>;
        let answer: Arc<std::sync::Mutex<e2e::PeerResult>> =
            Arc::new(std::sync::Mutex::new(Ok(json!({"plan": null}))));
        let asked: Asked = Default::default();
        let (a, n) = (answer.clone(), asked.clone());
        assert!(st.set_peer_link(Box::new(move |_, method, params| {
            n.lock().unwrap().push((method, params));
            let r = a.lock().unwrap().clone();
            Box::pin(async move { r })
        })));
        let me = Machine::of(&st);
        let caller = Caller::local(&me, &s.id, &s.name);
        let r = tool_plan_get(&st, &me, &caller, json!({"session": "Lejano/abcd1234"}))
            .await
            .unwrap();
        assert_eq!(r, json!({"plan": null}));
        assert_eq!(
            *asked.lock().unwrap(),
            [(
                "plan_get".to_owned(),
                json!({"session": "abcd1234", "caller": {"id": s.id, "name": "api", "privileged": false}})
            )]
        );
        let plan = json!({"plan": {"phases": [], "updated": 1}, "progress": "0/0"});
        *answer.lock().unwrap() = Ok(plan.clone());
        let r = tool_plan_get(&st, &me, &caller, json!({"session": "Lejano/abcd1234"}))
            .await
            .unwrap();
        assert_eq!(r, plan);
        // Un nido de antes: no la deja pedir desde otro equipo (o no la conoce).
        for old in [
            (
                400,
                "«plan_get» no se puede pedir desde otro equipo".to_owned(),
            ),
            (404, "no hay ninguna herramienta \"plan_get\"".to_owned()),
        ] {
            *answer.lock().unwrap() = Err(old);
            let e = tool_plan_get(&st, &me, &caller, json!({"session": "Lejano/abcd1234"}))
                .await
                .unwrap_err();
            assert_eq!(e.1, "ese equipo no tiene planes (su nido es anterior)");
        }
        // Otro error, tal cual.
        *answer.lock().unwrap() = Err((404, "no existe esa sesión".to_owned()));
        let e = tool_plan_get(&st, &me, &caller, json!({"session": "Lejano/abcd1234"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.0, e.1.as_str()),
            (StatusCode::NOT_FOUND, "no existe esa sesión")
        );
    }

    /// `screen`, `type` y `keys` de una sesión de otro equipo se le piden a ese equipo, diciendo
    /// que quien llama es privilegiada; los de una que no lo es, ni se piden.
    #[tokio::test]
    async fn the_privileged_tools_go_to_the_other_machine() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (st, s) = with_plan_session(tmp.path()).await;
        st.group.add_member("lejano-id", "bWFj", "Lejano");
        type Asked = Arc<std::sync::Mutex<Vec<(String, Value)>>>;
        let asked: Asked = Default::default();
        let n = asked.clone();
        assert!(st.set_peer_link(Box::new(move |_, method, params| {
            n.lock().unwrap().push((method, params));
            Box::pin(async move { Ok(json!({"ok": true})) })
        })));
        let me = Machine::of(&st);
        let mut director = s.clone();
        director.privileged = true;
        let director = Caller::session(&me, &st.paths, &director);
        let normal = Caller::session(&me, &st.paths, &s);
        let steps = json!([{"key": "Esc"}, {"text": "/mcp"}, {"key": "Enter"}]);
        let calls = [
            ("screen", json!({"session": "Lejano/abcd1234", "lines": 10})),
            (
                "type",
                json!({"session": "Lejano/abcd1234", "text": "hola"}),
            ),
            ("keys", json!({"session": "Lejano/abcd1234", "keys": steps})),
        ];
        for (tool, args) in &calls {
            let e = run_tool(&st, &me, &normal, tool, args.clone())
                .await
                .unwrap_err();
            assert_eq!(e.0, StatusCode::FORBIDDEN, "{tool}");
        }
        assert!(asked.lock().unwrap().is_empty());
        for (tool, args) in &calls {
            let r = run_tool(&st, &me, &director, tool, args.clone())
                .await
                .unwrap();
            assert_eq!(r, json!({"ok": true}), "{tool}");
        }
        let who = json!({"id": s.id, "name": "api", "privileged": true});
        assert_eq!(
            *asked.lock().unwrap(),
            [
                (
                    "screen".to_owned(),
                    json!({"session": "abcd1234", "lines": 10, "caller": who})
                ),
                (
                    "type".to_owned(),
                    json!({"session": "abcd1234", "text": "hola", "caller": who})
                ),
                (
                    "keys".to_owned(),
                    json!({"session": "abcd1234", "keys": steps, "caller": who})
                ),
            ]
        );
        // Unas teclas que no existen, ni se piden.
        let e = run_tool(
            &st,
            &me,
            &director,
            "keys",
            json!({"session": "Lejano/abcd1234", "keys": [{"key": "F13"}]}),
        )
        .await
        .unwrap_err();
        assert_eq!(e.1, "tecla desconocida: «F13»");
        assert_eq!(asked.lock().unwrap().len(), 3);
        // Ni sobre sí misma escrita con su equipo.
        let mine = format!("{}/{}", me.name, s.id);
        let e = run_tool(&st, &me, &director, "screen", json!({"session": mine}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.0, e.1.as_str()),
            (StatusCode::BAD_REQUEST, "no puedes hacerlo sobre ti misma")
        );
    }

    fn remote(id: &str) -> Caller {
        Caller::remote(
            &me(Some("k123")),
            &mac(),
            Some(json!({"id": id, "name": "padre"})),
        )
        .unwrap()
    }

    #[test]
    fn local_and_remote_callers() {
        let m = me(Some("k123"));
        let here = Caller::local(&m, "padre1", "padre");
        assert_eq!(here.address(), "k123/padre1");
        assert_eq!((here.machine_name.as_str(), here.local), ("Portatil", true));
        let there = remote("padre1");
        assert_eq!(there.address(), "mac-id/padre1");
        assert_eq!(
            (
                there.machine_name.as_str(),
                there.name.as_str(),
                there.local
            ),
            ("Mac", "padre", false)
        );
        // Sin hub, la de aquí va por el nombre del equipo.
        assert_eq!(
            Caller::local(&me(None), "padre1", "padre").address(),
            "Portatil/padre1"
        );
        // Cada una lleva sus cursores: la de aquí por su id (así se olvidan al borrarla), la de
        // otro equipo por su dirección.
        assert_eq!(here.reader(), "padre1");
        assert_eq!(there.reader(), "mac-id/padre1");
    }

    #[test]
    fn who_is_privileged_comes_from_the_registry_or_from_the_callers_machine() {
        let m = me(Some("k123"));
        // La de aquí: de su sesión en el registro.
        let mut s = target("dir1", None, false);
        assert!(!Caller::session(&m, &test_paths(), &s).privileged);
        s.privileged = true;
        let here = Caller::session(&m, &test_paths(), &s);
        assert!(here.privileged && here.local);
        assert_eq!(here.address(), format!("k123/{}", s.id));
        // La de otro equipo: lo que diga su equipo; un nido de antes no lo dice (no lo es).
        assert!(!remote("padre1").privileged);
        let there = Caller::remote(
            &m,
            &mac(),
            Some(json!({"id": "padre1", "name": "padre", "privileged": true})),
        )
        .unwrap();
        assert!(there.privileged);
        // Y lo que se manda al reenviar dice lo que es la de aquí.
        assert_eq!(
            here.forwarded(),
            json!({"id": s.id, "name": "dir1", "privileged": true})
        );
    }

    /// Unas rutas que no existen (ninguna sesión es la de «consultas»).
    fn test_paths() -> Paths {
        let d = PathBuf::from("/nido-que-no-existe");
        Paths {
            runtime: d.join("run"),
            data: d.join("data"),
            state: d.join("state"),
            config: d.join("config"),
            home: d.clone(),
            server: None,
        }
    }

    /// Una sesión de Claude de aquí, abierta por `opened_by`.
    fn target(name: &str, opened_by: Option<&str>, privileged: bool) -> Session {
        Session {
            id: new_id(),
            name: name.into(),
            cwd: "/tmp".into(),
            argv: vec!["claude".into()],
            env: vec![],
            autostart: false,
            created: 0,
            claude: Some(ClaudeLink {
                session_id: "conv".into(),
                config_dir: None,
                account: None,
                inside_shell: false,
            }),
            folder: None,
            finished: 0,
            stopped: 0,
            seen: 0,
            opened_by: opened_by.map(str::to_owned),
            alerts: vec![],
            privileged,
            provider: None,
            browser: None,
        }
    }

    #[test]
    fn what_each_session_may_do_to_another() {
        let m = me(Some("k123"));
        let director = Caller::session(&m, &test_paths(), &target("directora", None, true));
        let mother = Caller::local(&m, "padre1", "padre");
        let child = target("hija", Some("k123/padre1"), false);
        let other = target("otra", None, false);
        let peer = target("par", None, true);
        let code = |r: Result<(), Fail>| r.map_err(|f| (f.0, f.1)).err().map(|e| e.0);
        // `answer`: la madre, las que abrió; la privilegiada, cualquiera que no lo sea.
        assert!(may_act(&m, &mother, &child, Act::Answer).is_ok());
        let e = may_act(&m, &mother, &other, Act::Answer).unwrap_err();
        assert_eq!(
            (e.0, e.1.as_str()),
            (
                StatusCode::FORBIDDEN,
                "solo puedes contestar las sesiones que abriste"
            )
        );
        assert!(may_act(&m, &director, &child, Act::Answer).is_ok());
        assert!(may_act(&m, &director, &other, Act::Answer).is_ok());
        // `screen`, `type` y `keys`: solo la privilegiada.
        for act in [Act::Screen, Act::Type, Act::Keys] {
            assert!(may_act(&m, &director, &other, act).is_ok());
            let e = may_act(&m, &mother, &child, act).unwrap_err();
            assert_eq!(e.0, StatusCode::FORBIDDEN);
            assert_eq!(
                e.1,
                format!("solo una sesión privilegiada puede usar «{}»", act.tool())
            );
        }
        // Ni contra otra privilegiada ni contra sí misma.
        for act in [Act::Answer, Act::Screen, Act::Type, Act::Keys] {
            let e = may_act(&m, &director, &peer, act).unwrap_err();
            assert_eq!(
                (e.0, e.1.as_str()),
                (
                    StatusCode::FORBIDDEN,
                    "una sesión privilegiada no puede actuar sobre otra privilegiada"
                )
            );
            let mut me_too = target("directora", None, false);
            me_too.id = director.id.clone();
            assert_eq!(
                code(may_act(&m, &director, &me_too, act)),
                Some(StatusCode::BAD_REQUEST)
            );
        }
        // La de otro equipo con el mismo id no es ella.
        let remote_director = Caller::remote(
            &m,
            &mac(),
            Some(json!({"id": other.id, "name": "x", "privileged": true})),
        )
        .unwrap();
        assert!(may_act(&m, &remote_director, &other, Act::Keys).is_ok());
        assert_eq!(
            code(may_act(&m, &remote_director, &peer, Act::Keys)),
            Some(StatusCode::FORBIDDEN)
        );
        // Ni la madre contesta a una hija suya que el usuario hizo privilegiada.
        let mut marked = child.clone();
        marked.privileged = true;
        let e = may_act(&m, &mother, &marked, Act::Answer).unwrap_err();
        assert_eq!(
            (e.0, e.1.as_str()),
            (
                StatusCode::FORBIDDEN,
                "esa sesión es privilegiada: solo el usuario puede actuar sobre ella"
            )
        );
        // Solo sobre sesiones de Claude; y `type` y `keys`, solo si es Claude directamente (con
        // una shell detrás, lo escrito iría a ella).
        let mut shell = other.clone();
        shell.argv = vec!["bash".into()];
        for act in [Act::Answer, Act::Screen] {
            assert!(may_act(&m, &director, &shell, act).is_ok(), "{act:?}");
        }
        for act in [Act::Type, Act::Keys] {
            let e = may_act(&m, &director, &shell, act).unwrap_err();
            assert_eq!(
                (e.0, e.1),
                (
                    StatusCode::BAD_REQUEST,
                    format!(
                        "«{}» solo vale en una sesión que es Claude directamente, sin una shell \
                         detrás",
                        act.tool()
                    )
                )
            );
        }
        let mut not_claude = other.clone();
        not_claude.claude = None;
        for act in [Act::Answer, Act::Screen, Act::Type, Act::Keys] {
            let e = may_act(&m, &director, &not_claude, act).unwrap_err();
            assert_eq!(
                (e.0, e.1.as_str()),
                (StatusCode::BAD_REQUEST, "solo sobre sesiones de Claude")
            );
        }
        // Una de utebo/ia: `screen` y `answer`, sí; `type` y `keys`, no (la clave va en el
        // entorno de su Claude).
        let mut utebo = other.clone();
        utebo.provider = Some(crate::utebo::Provider::Utebo {
            model: "glm".into(),
        });
        for act in [Act::Answer, Act::Screen] {
            assert!(may_act(&m, &director, &utebo, act).is_ok(), "{act:?}");
        }
        for act in [Act::Type, Act::Keys] {
            let e = may_act(&m, &director, &utebo, act).unwrap_err();
            assert_eq!(e.0, StatusCode::FORBIDDEN, "{act:?}");
            assert_eq!(
                e.1,
                format!(
                    "«{}» no vale en una sesión de utebo/ia: su Claude lleva la clave de \
                     utebo/ia en el entorno",
                    act.tool()
                )
            );
        }
    }

    /// `rename`: a sí misma (también una privilegiada), las que abrió y, una privilegiada,
    /// cualquiera; nunca otra privilegiada.
    #[test]
    fn who_may_rename_whom() {
        let m = me(Some("k123"));
        let director_s = target("directora", None, true);
        let director = Caller::session(&m, &test_paths(), &director_s);
        let mother_s = target("padre", None, false);
        let mother = Caller::local(&m, &mother_s.id, "padre");
        let child = target(
            "hija",
            Some(format!("k123/{}", mother_s.id).as_str()),
            false,
        );
        let other = target("otra", None, false);
        let peer = target("par", None, true);
        let err = |r: Result<(), Fail>| {
            let e = r.unwrap_err();
            (e.0, e.1)
        };
        // A sí misma, sí (también la privilegiada).
        assert!(may_rename(&m, &mother, &mother_s).is_ok());
        assert!(may_rename(&m, &director, &director_s).is_ok());
        // Las que abrió, sí; las demás, no.
        assert!(may_rename(&m, &mother, &child).is_ok());
        assert_eq!(
            err(may_rename(&m, &mother, &other)),
            (
                StatusCode::FORBIDDEN,
                "solo puedes renombrarte a ti misma o a las sesiones que abriste".into()
            )
        );
        // La privilegiada, cualquiera que no lo sea. (Que sea de Claude no lo mira `may_rename`:
        // `tool_rename` solo encuentra las de Claude, salvo la propia; ver `the_rename_tool`.)
        assert!(may_rename(&m, &director, &child).is_ok());
        assert!(may_rename(&m, &director, &other).is_ok());
        // Sobre una privilegiada, nadie más: ni otra privilegiada ni quien la abrió.
        assert_eq!(
            err(may_rename(&m, &director, &peer)),
            (
                StatusCode::FORBIDDEN,
                "una sesión privilegiada no puede actuar sobre otra privilegiada".into()
            )
        );
        let mut marked = child.clone();
        marked.privileged = true;
        assert_eq!(
            err(may_rename(&m, &mother, &marked)),
            (
                StatusCode::FORBIDDEN,
                "esa sesión es privilegiada: solo el usuario puede actuar sobre ella".into()
            )
        );
        // De otro equipo: la que tiene el mismo id que una de aquí no es ella; la que la abrió
        // (por su dirección) sí; y la privilegiada (lo dice su equipo), cualquiera.
        let same_id =
            Caller::remote(&m, &mac(), Some(json!({"id": other.id, "name": "otra"}))).unwrap();
        assert_eq!(
            err(may_rename(&m, &same_id, &other)).0,
            StatusCode::FORBIDDEN
        );
        let remote_mother = remote("padre1");
        let remote_child = target("hija", Some("mac-id/padre1"), false);
        assert!(may_rename(&m, &remote_mother, &remote_child).is_ok());
        assert_eq!(
            err(may_rename(&m, &remote_mother, &child)).0,
            StatusCode::FORBIDDEN
        );
        let remote_director = Caller::remote(
            &m,
            &mac(),
            Some(json!({"id": "dir1", "name": "x", "privileged": true})),
        )
        .unwrap();
        assert!(may_rename(&m, &remote_director, &other).is_ok());
        assert_eq!(
            err(may_rename(&m, &remote_director, &peer)).0,
            StatusCode::FORBIDDEN
        );
    }

    /// `rename` de punta a punta en un nido de prueba: sin `session` o con la suya, la que llama;
    /// la que abrió; otra, no; la privilegiada, sí; y el nombre, con las reglas del registro
    /// (repetido, «nido» o no válido, no).
    #[tokio::test]
    async fn the_rename_tool() {
        let _limit = crate::watchdog::limit(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        let (st, mother_s) = with_plan_session(tmp.path()).await;
        let me = Machine::of(&st);
        let (child, other, director_s, shell) = {
            let mut reg = st.registry.lock().await;
            let child = reg
                .add(target(
                    "hija",
                    Some(me.address(&mother_s.id).as_str()),
                    false,
                ))
                .unwrap();
            let other = reg.add(target("otra", None, false)).unwrap();
            let director = reg.add(target("directora", None, true)).unwrap();
            let mut shell = target("shell", None, false);
            shell.claude = None;
            let shell = reg.add(shell).unwrap();
            (child, other, director, shell)
        };
        let mother = Caller::local(&me, &mother_s.id, &mother_s.name);
        let director = Caller {
            privileged: true,
            ..Caller::local(&me, &director_s.id, &director_s.name)
        };
        let rename = |caller: &Caller, args: Value| {
            let caller = caller.clone();
            let (st, me) = (st.clone(), Machine::of(&st));
            async move { run_tool(&st, &me, &caller, "rename", args).await }
        };
        let name_of = |id: String| {
            let st = st.clone();
            async move { st.registry.lock().await.get(&id).unwrap().name.clone() }
        };

        // Sin `session` (o vacía), la que llama; con la suya, también. Y se publica la vista de
        // las sesiones (como al renombrar desde la web).
        let drain = || tokio::time::timeout(Duration::from_millis(50), st.refresh.notified());
        let _ = drain().await;
        let r = rename(&mother, json!({"name": "madre"})).await.unwrap();
        assert!(drain().await.is_ok(), "renombrada: la lista se entera");
        assert_eq!(
            r,
            json!({"session": me.shown(&mother_s.id), "name": "madre"})
        );
        rename(&mother, json!({"session": "", "name": "madre2"}))
            .await
            .unwrap();
        assert_eq!(name_of(mother_s.id.clone()).await, "madre2");
        rename(
            &mother,
            json!({"session": me.shown(&mother_s.id), "name": " madre3 "}),
        )
        .await
        .unwrap();
        assert_eq!(name_of(mother_s.id.clone()).await, "madre3");
        // La que abrió, sí; otra, no (y no cambia).
        rename(&mother, json!({"session": child.id, "name": "hija2"}))
            .await
            .unwrap();
        assert_eq!(name_of(child.id.clone()).await, "hija2");
        let e = rename(&mother, json!({"session": other.id, "name": "x"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.0, e.1.as_str()),
            (
                StatusCode::FORBIDDEN,
                "solo puedes renombrarte a ti misma o a las sesiones que abriste"
            )
        );
        assert_eq!(name_of(other.id.clone()).await, "otra");
        // La privilegiada, cualquiera; la que no lo es, a ella no.
        rename(&director, json!({"session": other.id, "name": "otra2"}))
            .await
            .unwrap();
        assert_eq!(name_of(other.id.clone()).await, "otra2");
        let e = rename(&mother, json!({"session": director_s.id, "name": "y"}))
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::FORBIDDEN);
        // Una sesión sin Claude no se encuentra, ni para la privilegiada (como en las demás
        // herramientas): 404, y no cambia.
        let e = rename(&director, json!({"session": shell.id, "name": "shell2"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.0, e.1.as_str()),
            (StatusCode::NOT_FOUND, "no existe esa sesión")
        );
        assert_eq!(name_of(shell.id.clone()).await, "shell");
        // El nombre: repetido, reservado o no válido, no (con el error del registro).
        let e = rename(&mother, json!({"name": "otra2"})).await.unwrap_err();
        assert_eq!(
            (e.0, e.1.as_str()),
            (
                StatusCode::BAD_REQUEST,
                "ya hay una sesión llamada \"otra2\""
            )
        );
        let e = rename(&mother, json!({"name": "nido"})).await.unwrap_err();
        assert_eq!(e.0, StatusCode::BAD_REQUEST);
        assert_eq!(
            e.1,
            crate::registry::RegistryError::Reserved("nido".into()).to_string()
        );
        let e = rename(&mother, json!({"name": "con espacio"}))
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::BAD_REQUEST);
        assert!(e.1.starts_with("nombre no válido"), "{}", e.1);
        assert_eq!(name_of(mother_s.id.clone()).await, "madre3");
        // Una que no existe, y sin nombre.
        let e = rename(&mother, json!({"session": "nada", "name": "z"}))
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::NOT_FOUND);
        let e = rename(&mother, json!({})).await.unwrap_err();
        assert_eq!(e.0, StatusCode::BAD_REQUEST);
        // Desde otro equipo, sin `session` no hay a quién: la suya no es de aquí.
        let e = run_tool(&st, &me, &remote("padre1"), "rename", json!({"name": "z"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.0, e.1.as_str()),
            (StatusCode::BAD_REQUEST, "falta session")
        );
        assert!(PEER_TOOLS.contains(&"rename"));
    }

    #[test]
    fn what_is_remembered_of_the_privileged_tools() {
        let a = Acts::default();
        // La caja, por guardián: con otro (otro arranque), se vuelve a mirar.
        assert!(!a.box_seen("s1", Some(10)));
        a.saw_box("s1", Some(10));
        assert!(a.box_seen("s1", Some(10)));
        assert!(!a.box_seen("s1", Some(11)));
        assert!(!a.box_seen("s1", None));
        assert!(!a.box_seen("s2", Some(10)));
        a.saw_box("s2", None);
        assert!(!a.box_seen("s2", None));
        // Las lecturas de la pantalla, una por minuto y sesión al registro.
        let t = Instant::now();
        assert!(a.screen_log_due("s1", t));
        assert!(!a.screen_log_due("s1", t + Duration::from_secs(59)));
        assert!(a.screen_log_due("s2", t + Duration::from_secs(1)));
        assert!(a.screen_log_due("s1", t + SCREEN_LOG_EVERY));
    }

    #[test]
    fn who_answered_goes_once_in_the_next_screen() {
        let a = Answers::default();
        let t0 = Instant::now();
        let mut seen = a.last();
        // Nada apuntado.
        assert!(!a.due("s1", seen, t0));
        assert_eq!(a.by_for("s1", &mut seen, t0), None);
        // Uno de antes de abrirse el WebSocket no es suyo.
        a.answered("s1", "vieja", t0);
        let mut seen = a.last();
        assert!(!a.due("s1", seen, t0));
        assert_eq!(a.by_for("s1", &mut seen, t0), None);
        // Contesta la directora: la pantalla siguiente (y solo esa) lo dice, en esa sesión.
        a.answered("s1", "directora", t0);
        assert!(a.due("s1", seen, t0));
        assert!(!a.due("s2", seen, t0));
        assert_eq!(a.by_for("s2", &mut seen, t0), None);
        assert_eq!(a.by_for("s1", &mut seen, t0).as_deref(), Some("directora"));
        assert!(!a.due("s1", seen, t0));
        assert_eq!(a.by_for("s1", &mut seen, t0), None);
        // Otro WebSocket que ya estaba abierto también lo dice.
        let mut other = seen - 1;
        assert_eq!(a.by_for("s1", &mut other, t0).as_deref(), Some("directora"));
        // Otra vez la misma: otra vez.
        a.answered("s1", "directora", t0);
        assert_eq!(a.by_for("s1", &mut seen, t0).as_deref(), Some("directora"));
        // Pasado el rato, ya no vale.
        a.answered("s1", "otra", t0);
        assert!(!a.due("s1", seen, t0 + ANSWERED_TTL));
        assert_eq!(a.by_for("s1", &mut seen, t0 + ANSWERED_TTL), None);
    }

    #[test]
    fn the_lines_before_the_screen() {
        let screen = "fila 1\nfila 2";
        let history = "\x1b[32muno\x1b[m\ndos\ntres\nfila 1\nfila 2\n";
        assert_eq!(lines_before(history, screen, 2), "dos\ntres");
        assert_eq!(lines_before(history, screen, 10), "uno\ndos\ntres");
        assert_eq!(lines_before(history, screen, 0), "");
        // Nada antes de la pantalla.
        assert_eq!(lines_before("fila 1\nfila 2", screen, 5), "");
        // El final no es la pantalla tal cual (cambió, o Windows parte las filas de otro modo):
        // fuera tantas líneas como tiene.
        assert_eq!(
            lines_before("uno\ndos\notra 1\notra 2", screen, 5),
            "uno\ndos"
        );
        // Ni a media línea: «xfila 1» no es la pantalla.
        assert_eq!(lines_before("uno\nxfila 1\nfila 2", screen, 5), "uno");
    }

    #[test]
    fn the_screen_fits_dropping_the_oldest_lines_before() {
        let line = |i: usize| format!("línea {i} ñ{}", "x".repeat(50));
        let before: Vec<String> = (0..2000).map(line).collect();
        let mut out = ScreenOut {
            state: Status::Idle,
            screen: "pantalla".into(),
            cursor: Some(CursorAt { row: 1, col: 3 }),
            before: Some(before.join("\n")),
            question: None,
            note: None,
            truncated: false,
        };
        fit_screen(&mut out, 10_000);
        assert!(json_len(&out) <= 10_000);
        assert!(out.truncated);
        let kept = out.before.clone().unwrap();
        // Las más nuevas, enteras.
        assert!(kept.ends_with(&line(1999)), "{kept}");
        assert!(kept.starts_with("línea "), "{kept}");
        assert_eq!(out.screen, "pantalla");
        // Si ni así cabe, sin las de antes.
        fit_screen(&mut out, 50);
        assert_eq!(out.before, None);
        // Lo que cabe, tal cual.
        let mut small = ScreenOut {
            before: Some("a\nb".into()),
            truncated: false,
            ..out.clone()
        };
        fit_screen(&mut small, MAX_READ);
        assert_eq!(small.before.as_deref(), Some("a\nb"));
        assert!(!small.truncated);
        let v = serde_json::to_value(&small).unwrap();
        assert_eq!(v["cursor"], json!({"row": 1, "col": 3}));
        assert!(v.get("truncated").is_none() && v.get("question").is_none());
    }

    #[test]
    fn the_log_says_who_on_what_and_what_but_never_the_text() {
        let m = me(Some("k123"));
        let director = Caller::session(&m, &test_paths(), &target("directora", None, true));
        let t = target("hija", None, false);
        let line = act_line(&director, &t, &answer_summary(Some("2"), None), None);
        assert_eq!(
            line,
            format!(
                "nido: «directora» de {} (k123/{}) contesta la opción «2» en «hija» ({})",
                m.name, director.id, t.id
            )
        );
        // Con texto: cuánto, no qué.
        let what = answer_summary(Some("No\u{1b}[2J"), Some("la clave es 1234"));
        assert_eq!(
            what,
            "contesta la opción «No[2J» con un texto de 16 caracteres"
        );
        assert!(!what.contains("1234"));
        let keys = [
            prompt::KeyStep {
                key: Some("Esc".into()),
                text: None,
            },
            prompt::KeyStep {
                key: None,
                text: Some("contraseña".into()),
            },
        ];
        let line = act_line(
            &remote("padre1"),
            &t,
            &format!("pulsa {}", prompt::keys_summary(&keys)),
            Some("la sesión se ha cerrado"),
        );
        assert!(
            line.ends_with(&format!(
                "pulsa Esc, texto de 10 caracteres en «hija» ({}): no se pudo (la sesión se ha cerrado)",
                t.id
            )),
            "{line}"
        );
        assert!(line.contains("mac-id/padre1"), "{line}");
        assert!(!line.contains("contraseña"), "{line}");
        // Un nombre de otro equipo, sin caracteres de control y corto.
        let mut odd = remote("padre1");
        odd.name = format!("a\nb{}", "x".repeat(200));
        let line = act_line(&odd, &t, "escribe un texto de 3 caracteres", None);
        assert!(
            !line.contains('\n') && line.contains("«ab") && line.contains("…»"),
            "{line}"
        );
    }

    #[test]
    fn only_a_privileged_session_sees_its_tools_work() {
        let m = me(Some("k123"));
        let director = Caller::session(&m, &test_paths(), &target("directora", None, true));
        let normal = Caller::session(&m, &test_paths(), &target("normal", None, false));
        for act in [Act::Screen, Act::Type, Act::Keys] {
            assert!(privileged_only(&director, act).is_ok());
            let e = privileged_only(&normal, act).unwrap_err();
            assert_eq!(e.0, StatusCode::FORBIDDEN);
            assert_eq!(
                e.1,
                format!("solo una sesión privilegiada puede usar «{}»", act.tool())
            );
        }
        // Y van también por el canal de otro equipo.
        for t in ["screen", "type", "keys"] {
            assert!(PEER_TOOLS.contains(&t), "{t}");
        }
    }

    #[test]
    fn ownership_by_canonical_address() {
        let m = me(Some("k123"));
        let here = Caller::local(&m, "padre1", "padre");
        let there = remote("padre1");
        // Abierta por la de aquí (con el id en el hub o, sin él, con el nombre).
        for by in ["k123/padre1", "Portatil/padre1"] {
            assert!(here.owns(&m, Some(by)), "{by}");
            assert!(!there.owns(&m, Some(by)), "{by}: mismo id, otro equipo");
        }
        // Abierta por la del Mac.
        assert!(there.owns(&m, Some("mac-id/padre1")));
        assert!(there.owns(&m, Some(" mac-id/padre1 ")));
        assert!(!here.owns(&m, Some("mac-id/padre1")));
        assert!(!remote("otra").owns(&m, Some("mac-id/padre1")));
        assert!(!there.owns(&m, Some("padre1")));
        assert!(!there.owns(&m, None) && !here.owns(&m, None));
    }

    #[test]
    fn remote_caller_must_be_valid() {
        let m = me(Some("k123"));
        let remote_with = |v: Option<Value>| Caller::remote(&m, &mac(), v);
        let bad = |v: Option<Value>| remote_with(v).unwrap_err();
        assert_eq!(bad(None).1, "falta la sesión que llama");
        assert_eq!(bad(None).0, StatusCode::BAD_REQUEST);
        for id in ["", "a/b", "../x", "x y", "ñ", &"a".repeat(65)] {
            assert!(
                bad(Some(json!({"id": id, "name": "n"})))
                    .1
                    .starts_with("sesión que llama no válida"),
                "{id:?}"
            );
        }
        assert!(
            bad(Some(json!("ab")))
                .1
                .starts_with("sesión que llama no válida")
        );
        assert!(
            bad(Some(json!({"name": "n"})))
                .1
                .starts_with("sesión que llama no válida")
        );
        // Lo que no conoce, se deja (versiones más nuevas pueden mandar más).
        let c = remote_with(Some(json!({"id": "ab", "name": "n", "luego": 1}))).unwrap();
        assert_eq!(c.id, "ab");
        // El nombre, sin caracteres de control y no muy largo; sin nombre, el id.
        let c = remote_with(Some(
            json!({"id": "a_B-9", "name": format!("  pa\u{7}dre{}", "x".repeat(100))}),
        ))
        .unwrap();
        assert!(c.name.starts_with("padre"), "{}", c.name);
        assert_eq!(c.name.chars().count(), 64);
        for v in [json!({"id": "ab", "name": "  "}), json!({"id": "ab"})] {
            assert_eq!(
                remote_with(Some(v)).unwrap().name,
                "ab",
                "sin nombre, el id"
            );
        }
    }

    #[test]
    fn remote_machine_name_is_cleaned_and_never_this_one() {
        let m = me(Some("k123"));
        let who = Some(json!({"id": "ab", "name": "padre"}));
        let member = |id: &str, name: &str| crate::group::Member {
            id: id.into(),
            name: name.into(),
            ..mac()
        };
        let c = Caller::remote(
            &m,
            &member("mac-id", &format!(" \u{1b}[31mMac{}\n", "x".repeat(100))),
            who.clone(),
        )
        .unwrap();
        assert!(c.machine_name.starts_with("[31mMac"), "{}", c.machine_name);
        assert_eq!(c.machine_name.chars().count(), 64);
        let c = Caller::remote(&m, &member("mac-id", " \t "), who.clone()).unwrap();
        assert_eq!(c.machine_name, "mac-id", "sin nombre, su id");
        // Un miembro cuyo id es el de este equipo (o su nombre, sin hub): no, su dirección
        // sería de aquí.
        for (id, name) in [("k123", "Mac"), ("Portatil", "Mac")] {
            let e = Caller::remote(&m, &member(id, name), who.clone()).unwrap_err();
            assert_eq!(
                e.1, "la sesión que llama no puede ser de este equipo",
                "{id} {name}"
            );
        }
        // Con el mismo nombre, sí: WSL toma el nombre del Windows en que corre, y la dirección
        // va por el id.
        for name in ["portatil", "k123", " Portatil\u{7} "] {
            let c = Caller::remote(&m, &member("mac-id", name), who.clone()).unwrap();
            assert_eq!(c.address(), "mac-id/ab", "{name}");
        }
    }

    #[test]
    fn trust_note_says_who_was_told() {
        let cwd = Path::new("/p/x");
        assert_eq!(
            i18n::english(&trust_note(cwd, true)),
            "the session is waiting for the user to trust the folder /p/x; only the user can do \
             that (they have been told)"
        );
        assert_eq!(
            i18n::english(&trust_note(cwd, false)),
            "the session is waiting for the user to trust the folder /p/x; only the user can do \
             that"
        );
    }

    #[test]
    fn open_limits_per_machine() {
        // (en marcha) de las abiertas desde ese equipo.
        let ok = |alive: &[bool]| open_allowed(alive.iter().copied());
        assert!(ok(&[]));
        assert!(ok(&[true; 9]));
        assert!(!ok(&[true; 10]));
        // Las paradas no cuentan para las 10…
        let mut many = vec![true; 9];
        many.extend([false; 40]);
        assert!(ok(&many));
        // …pero sí para las 50.
        many.push(false);
        assert!(!ok(&many));
        assert_eq!((MAX_REMOTE_OPEN, MAX_REMOTE_REGISTERED), (10, 50));
    }

    #[test]
    fn states() {
        assert_eq!(status(false, true, true, true), Status::Stopped);
        assert_eq!(status(true, true, true, true), Status::Question);
        assert_eq!(status(true, true, true, false), Status::Working);
        // Viva y Claude aún sin apuntarse: arrancando.
        assert_eq!(status(true, false, false, false), Status::Working);
        // La pantalla de confianza en la carpeta sale antes de que Claude se apunte.
        assert_eq!(status(true, false, false, true), Status::Question);
        assert_eq!(status(true, true, false, false), Status::Idle);
        assert!(!Status::Working.settled());
        assert!(Status::Idle.settled() && Status::Question.settled() && Status::Stopped.settled());
        assert_eq!(serde_json::to_value(Status::Question).unwrap(), "question");
    }

    fn turn(role: &'static str, text: &str) -> Turn {
        Turn {
            role,
            text: text.into(),
        }
    }

    #[test]
    fn turns_keep_who_and_what() {
        let items = vec![
            ChatItem::User {
                id: "u".into(),
                at: 0,
                ts: None,
                text: "mira esto".into(),
                images: 2,
            },
            ChatItem::Assistant {
                id: "a".into(),
                at: 0,
                ts: None,
                text: "  Vale.\n".into(),
            },
            ChatItem::Assistant {
                id: "b".into(),
                at: 0,
                ts: None,
                text: "  ".into(),
            },
            ChatItem::Tool {
                id: "t".into(),
                at: 0,
                ts: None,
                tool_id: "t1".into(),
                name: "Bash".into(),
                summary: "ls".into(),
                input: "{}".into(),
                result: Some("mucho".into()),
                is_error: false,
                ask: None,
                plan: None,
                answers: None,
            },
            ChatItem::Notice {
                id: "n".into(),
                at: 0,
                ts: None,
                text: "terminó".into(),
                status: None,
                result: None,
            },
        ];
        assert_eq!(
            turns(items),
            vec![
                turn("user", "mira esto [2 images]"),
                turn("assistant", "Vale."),
                turn("tool", "Bash: ls"),
                turn("notice", "terminó"),
            ]
        );
    }

    #[test]
    fn question_from_the_screen() {
        let screen = include_str!("../tests/pantallas/permiso.txt");
        let m = prompt::parse(screen).expect("menú");
        let q = Question::from(&m);
        assert_eq!(q.kind, prompt::Kind::Permission);
        assert_eq!(q.title.as_deref(), Some("Do you want to proceed?"));
        assert_eq!(q.options.first().map(String::as_str), Some("Yes"));
        assert_eq!(q.options.last().map(String::as_str), Some("No"));
        assert!(!q.free_text);
        let v = serde_json::to_value(&q).unwrap();
        assert_eq!(v["kind"], "permission");
    }

    fn out(turns: Vec<Turn>) -> ReadOut {
        ReadOut {
            state: Status::Idle,
            turns,
            question: None,
            truncated: false,
            delivery_error: None,
            note: None,
        }
    }

    #[test]
    fn fit_drops_the_oldest_turns() {
        let mut o = out((0..100)
            .map(|i| turn("user", &format!("{i:03}{}", "x".repeat(997))))
            .collect());
        let before = o.clone();
        let mut small = out(vec![turn("user", "hola")]);
        fit(&mut small, MAX_READ);
        assert!(!small.truncated);
        // No cabe, pero no hay turnos que quitar ni texto que cortar: no se dice que se recortó.
        let mut no_turns = out(vec![]);
        fit(&mut no_turns, 5);
        assert!(!no_turns.truncated);
        assert!(
            serde_json::to_value(&small)
                .unwrap()
                .get("truncated")
                .is_none()
        );

        fit(&mut o, MAX_READ);
        let len = serde_json::to_vec(&o).unwrap().len();
        assert!(len <= MAX_READ, "{len}");
        assert!(o.truncated);
        assert_eq!(serde_json::to_value(&o).unwrap()["truncated"], true);
        // Los que quedan son los últimos, enteros y en orden; y no sobra sitio para otro más.
        assert_eq!(o.turns.last(), before.turns.last());
        let first = before.turns.len() - o.turns.len();
        assert_eq!(o.turns[..], before.turns[first..]);
        let one_more = json_len(&o) + json_len(&before.turns[first - 1]) + 1;
        assert!(one_more > MAX_READ);
    }

    #[test]
    fn fit_cuts_a_single_huge_turn() {
        // Con caracteres que el JSON escapa y otros de varios bytes.
        let text = "á\"\n".repeat(30_000);
        let mut o = out(vec![turn("user", "antes"), turn("assistant", &text)]);
        fit(&mut o, MAX_READ);
        assert!(json_len(&o) <= MAX_READ);
        assert!(o.truncated);
        assert_eq!(o.turns.len(), 1);
        assert_eq!(o.turns[0].role, "assistant");
        assert!(o.turns[0].text.starts_with("á\"\n"));
        assert!(o.turns[0].text.ends_with(CUT));
        // Y se aprovecha el sitio: no se corta de más.
        assert!(json_len(&o) > MAX_READ - 16, "{}", json_len(&o));
    }

    #[test]
    fn json_width_is_what_serde_writes() {
        for c in [
            'a', 'á', '€', '😀', '"', '\\', '\n', '\t', '\u{1}', '\u{1f}', '\u{7f}', '\u{8}',
        ] {
            let s = c.to_string();
            assert_eq!(json_width(c) + 2, json_len(&s), "{c:?}");
        }
    }

    #[test]
    fn cursors_per_reader_and_target() {
        let c = Cursors::default();
        let p = PathBuf::from("/t/a.jsonl");
        assert_eq!(c.get("padre", "hija", &p), 0);
        assert!(c.advance("padre", "hija", &p, 0, 120));
        assert_eq!(c.get("padre", "hija", &p), 120);
        assert_eq!(c.get("otra", "hija", &p), 0, "cada una lleva la suya");
        // Otra lectura a la vez, que empezó en 0: llega tarde y no lo mueve.
        assert!(!c.advance("padre", "hija", &p, 0, 120));
        assert!(c.advance("padre", "hija", &p, 120, 300));
        assert_eq!(c.get("padre", "hija", &p), 300);
        // Otra transcripción (tras `/clear`): desde el principio.
        let b = Path::new("/t/b.jsonl");
        assert_eq!(c.get("padre", "hija", b), 0);
        assert!(c.advance("padre", "hija", b, 0, 10));
        c.forget("hija");
        assert_eq!(c.get("padre", "hija", b), 0);
    }

    #[test]
    fn remote_readers_are_capped() {
        let c = Cursors::default();
        let p = PathBuf::from("/t/a.jsonl");
        // Las de aquí no tienen tope.
        for i in 0..(MAX_REMOTE_READERS + 10) {
            assert!(c.advance(&format!("r{i}"), "hija", &p, 0, 5));
        }
        // Las de otros equipos, sí: fuera las más antiguas.
        for i in 0..(MAX_REMOTE_READERS + 2) {
            assert!(c.advance(&format!("mac/r{i}"), "hija", &p, 0, 7));
        }
        assert_eq!(c.get("mac/r0", "hija", &p), 0);
        assert_eq!(c.get("mac/r1", "hija", &p), 0);
        assert_eq!(c.get("mac/r2", "hija", &p), 7);
        assert_eq!(
            c.get(&format!("mac/r{}", MAX_REMOTE_READERS + 1), "hija", &p),
            7
        );
        assert_eq!(c.get("r0", "hija", &p), 5);
        // La que se vuelve a usar ya no es de las antiguas.
        assert!(c.advance("mac/r2", "hija", &p, 7, 9));
        assert!(c.advance("mac/nueva", "hija", &p, 0, 1));
        assert_eq!(c.get("mac/r2", "hija", &p), 9);
        assert_eq!(c.get("mac/r3", "hija", &p), 0);
    }

    fn entry_n(i: usize) -> Entry {
        Entry {
            session: format!("Portatil/{i:08}"),
            machine: "Portatil".into(),
            machine_id: "k123".into(),
            id: format!("{i:08}"),
            name: format!("sesion-{i}"),
            cwd: PathBuf::from(format!("/home/ana/proyectos/{}", "carpeta".repeat(20))),
            state: Status::Idle,
            since: None,
            opened_by: Some("mac-id/padre".into()),
            mine: false,
            channel: true,
            channel_error: None,
            delivery_error: None,
            plan: None,
            privileged: false,
        }
    }

    #[test]
    fn sessions_for_another_machine_fit_a_budget() {
        let few = fit_sessions((0..3).map(entry_n).collect(), MAX_READ);
        assert_eq!(few["sessions"].as_array().unwrap().len(), 3);
        assert!(few.get("truncated").is_none(), "{few}");
        let many = fit_sessions((0..2000).map(entry_n).collect(), MAX_READ);
        let len = serde_json::to_vec(&many).unwrap().len();
        assert!(len <= MAX_READ && MAX_READ < e2e::PEER_ROOM, "{len}");
        assert_eq!(many["truncated"], true);
        let kept = many["sessions"].as_array().unwrap();
        assert!(kept.len() > 10, "{}", kept.len());
        // Las primeras, en orden, y no cabía otra más.
        assert_eq!(kept[0]["id"], "00000000");
        assert_eq!(kept.last().unwrap()["id"], format!("{:08}", kept.len() - 1));
        assert!(len + json_len(&entry_n(kept.len())) + 1 > MAX_READ);
    }

    fn assistant_line(id: usize, text: &str) -> String {
        json!({"type":"assistant","uuid":format!("a{id}"),"message":{"content":[{"type":"text","text":text}]}})
            .to_string()
    }

    #[test]
    fn last_turns_reads_only_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        // Turnos grandes: los 3 últimos no caben en el primer trozo y hay que ir más atrás.
        let big = "x".repeat(200 * 1024);
        let lines: Vec<String> = (0..6)
            .map(|i| assistant_line(i, &format!("{i}{big}")))
            .collect();
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let t = last_turns(&path, 3).unwrap();
        let firsts: Vec<char> = t.iter().map(|t| t.text.chars().next().unwrap()).collect();
        assert_eq!(firsts, ['3', '4', '5']);
        assert!(t.iter().all(|t| t.text.len() == big.len() + 1), "enteros");
        // Más de los que hay: todos.
        assert_eq!(last_turns(&path, 99).unwrap().len(), 6);
        assert_eq!(last_turns(&path, 0).unwrap(), vec![]);
        // Una línea a medias al final tampoco cuenta.
        std::fs::write(
            &path,
            assistant_line(0, "a") + "\n" + &assistant_line(1, "b"),
        )
        .unwrap();
        assert_eq!(last_turns(&path, 5).unwrap(), vec![turn("assistant", "a")]);
    }

    #[test]
    fn line_start_skips_half_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t");
        std::fs::write(&path, "abc\ndef\n").unwrap();
        assert_eq!(line_start(&path, 0).unwrap(), 0);
        assert_eq!(line_start(&path, 1).unwrap(), 4);
        assert_eq!(line_start(&path, 4).unwrap(), 4, "ya es principio de línea");
        assert_eq!(line_start(&path, 5).unwrap(), 8);
    }

    #[test]
    fn wait_timeout_default_and_cap() {
        assert_eq!(wait_timeout(None), Duration::from_secs(600));
        assert_eq!(wait_timeout(Some(5)), Duration::from_secs(5));
        assert_eq!(wait_timeout(Some(99_999)), Duration::from_secs(1800));
    }

    fn dest(alive: bool, channel: bool, started: Option<u64>, mine: bool) -> Dest {
        Dest {
            alive,
            channel,
            started: started.map(Duration::from_secs),
            mine,
            refused: None,
        }
    }

    fn decided(d: Dest) -> Result<(Delivery, Option<String>), StatusCode> {
        decide(&d)
            .map(|x| (x.status, x.note.map(crate::i18n::english)))
            .map_err(|f| f.0)
    }

    #[test]
    fn send_decision_table() {
        use Delivery::*;
        let note = |s: &str| Some(s.to_owned());
        // Su pantalla dijo que no tiene channel: no, aunque acabe de arrancar, y con el porqué.
        let refused = |why| {
            let d = Dest {
                refused: Some(why),
                ..dest(true, false, Some(0), true)
            };
            decide(&d)
                .map(|_| ())
                .map_err(|f| (f.0, crate::i18n::english(&f.1)))
        };
        assert_eq!(
            refused(inbox::Refusal::Blocked),
            Err((
                StatusCode::CONFLICT,
                "this session does not accept messages (no channel): the organization of its \
                 Claude account does not allow channels (channelsEnabled)"
                    .to_owned()
            ))
        );
        assert_eq!(
            refused(inbox::Refusal::NoServer),
            Err((
                StatusCode::CONFLICT,
                "this session does not accept messages (no channel): its Claude does not have \
                 nido's MCP server"
                    .to_owned()
            ))
        );
        assert_eq!(
            refused(inbox::Refusal::NoClaude),
            Err((
                StatusCode::CONFLICT,
                "this session does not accept messages (no channel): its Claude is not running"
                    .to_owned()
            ))
        );
        // Su conversación sigue en un trabajo en segundo plano: tampoco, y que se sepa por qué
        // (no se escribe en su consola: el mensaje llegaría como si lo tecleara el usuario).
        assert_eq!(
            refused(inbox::Refusal::Parked),
            Err((
                StatusCode::CONFLICT,
                "this session does not accept messages now (no channel): Claude Code moved its \
                 conversation to a background job, which does not have nido's channel; try again \
                 when it is back in the foreground"
                    .to_owned()
            ))
        );
        // Parada, a la cola: al volver a lanzarla puede tenerlo.
        let d = Dest {
            refused: Some(inbox::Refusal::Blocked),
            ..dest(false, false, None, true)
        };
        assert_eq!(decide(&d).unwrap().status, Queued);
        // Parada: a la cola, se entrega al arrancar (lo que diga su channel no cuenta).
        assert_eq!(
            decided(dest(false, false, None, true)),
            Ok((
                Queued,
                note("queued; it will be delivered when the session starts")
            ))
        );
        assert_eq!(
            decided(dest(false, true, Some(9999), false)),
            Ok((
                Queued,
                note(
                    "queued; it will be delivered when the session starts, and the session \
                     decides whether to act on it"
                )
            ))
        );
        // Viva con channel: entregado; si no es suya, decide ella.
        assert_eq!(
            decided(dest(true, true, Some(9999), true)),
            Ok((Sent, None))
        );
        assert_eq!(
            decided(dest(true, true, None, false)),
            Ok((
                Sent,
                note("delivered; the session decides whether to act on it")
            ))
        );
        // Viva, sin channel y recién arrancada: a la cola.
        assert_eq!(
            decided(dest(true, false, Some(0), true)),
            Ok((
                Queued,
                note("queued; it will be delivered when the session has finished starting")
            ))
        );
        let (status, n) = decided(dest(true, false, Some(119), false)).unwrap();
        assert_eq!(status, Queued);
        assert!(n.unwrap().ends_with("decides whether to act on it"));
        // Arrancada hace rato, pero `nido serve` se acaba de reiniciar: aún puede volver.
        let up = Duration::from_secs(30);
        let holder = Some(Duration::from_secs(5000));
        assert_eq!(started(holder, up), up);
        assert_eq!(started(None, up), up);
        assert_eq!(
            started(Some(Duration::from_secs(7)), up),
            Duration::from_secs(7)
        );
        let after_restart = Dest {
            started: Some(started(holder, up)),
            ..dest(true, false, None, true)
        };
        assert_eq!(decided(after_restart).unwrap().0, Queued);
        let long_up = Dest {
            started: Some(started(holder, Duration::from_secs(600))),
            ..after_restart
        };
        assert_eq!(decided(long_up), Err(StatusCode::CONFLICT));
        // Sin channel desde hace rato (o sin saber cuándo arrancó): no admite mensajes.
        for d in [
            dest(true, false, Some(120), true),
            dest(true, false, Some(5000), false),
            dest(true, false, None, true),
        ] {
            assert_eq!(decided(d), Err(StatusCode::CONFLICT), "{d:?}");
        }
    }

    #[test]
    fn sending_to_yourself() {
        let m = grouped(Some("k123"), &[("mac-id", "Mac")]);
        for a in [
            "padre1",
            "Portatil/padre1",
            "k123/padre1",
            " portatil/padre1 ",
        ] {
            assert!(to_self(&m, a, "padre1"), "{a}");
        }
        assert!(!to_self(&m, "hija1", "padre1"));
        assert!(!to_self(&m, "Sobremesa/padre1", "padre1"));
        assert!(!to_self(&m, "Mac/padre1", "padre1"));
    }

    #[test]
    fn picked_up_when_taken_and_on_it() {
        use Status::*;
        assert!(!picked_up(false, Working, true), "aún en la bandeja");
        assert!(picked_up(true, Working, false));
        assert!(picked_up(true, Question, false), "fue directa a preguntar");
        assert!(!picked_up(true, Idle, false), "aún no se ha puesto");
        assert!(picked_up(true, Idle, true), "contestó enseguida");
    }

    fn seen(state: Status, taken: bool, replied: bool) -> Result<Seen, Fail> {
        Ok(Seen {
            state,
            taken,
            replied,
        })
    }

    fn down() -> Result<Seen, Fail> {
        Err(fail(
            StatusCode::BAD_GATEWAY,
            "sin conexión o versión antigua",
        ))
    }

    /// Lo que devuelve la espera de `send` (`pickup`) o de `read` (sin él) con lo que va viendo
    /// `status` (cada vuelta, el siguiente; el último se repite): cuántas veces se miró, cuántas
    /// se leyó y lo leído (`{"after": vueltas}`) o el error.
    async fn replay(
        seen: &[Result<Seen, Fail>],
        pickup_ms: Option<u64>,
        total_ms: u64,
    ) -> (usize, usize, Result<Value, (StatusCode, String)>) {
        let polls = std::cell::Cell::new(0);
        let reads = std::cell::Cell::new(0);
        // Un 5xx, del canal (como los que da `status_at` de otro equipo); lo demás, no.
        let again = |r: &Result<Seen, Fail>| match r {
            Ok(s) => Ok(*s),
            Err(f) if passing(f) => Err(Miss::Channel(Fail(f.0, f.1.clone()))),
            Err(f) => Err(Miss::Fatal(Fail(f.0, f.1.clone()))),
        };
        let r = wait_then_read(
            || {
                let i = polls.get();
                polls.set(i + 1);
                std::future::ready(again(&seen[i.min(seen.len() - 1)]))
            },
            || {
                reads.set(reads.get() + 1);
                std::future::ready(Ok(json!({ "after": polls.get() })))
            },
            pickup_ms.map(Duration::from_millis),
            Duration::from_millis(1),
            Duration::from_millis(total_ms),
        )
        .await;
        (polls.get(), reads.get(), r.map_err(|f| (f.0, f.1)))
    }

    #[tokio::test]
    async fn send_waits_for_pickup_then_for_the_answer() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        use Status::*;
        // Ya trabajaba en otra cosa (sin recogerlo), lo recoge, sigue trabajando y termina.
        let r = replay(
            &[
                seen(Working, false, false),
                seen(Idle, false, false),
                seen(Working, true, false),
                seen(Working, true, true),
                seen(Idle, true, true),
            ],
            Some(5000),
            10_000,
        )
        .await;
        assert_eq!(r, (5, 1, Ok(json!({"after": 5}))));
        // Recogido pero aún sin ponerse: se sigue esperando a que se ponga.
        let r = replay(
            &[
                seen(Idle, true, false),
                seen(Working, true, false),
                seen(Idle, true, true),
            ],
            Some(5000),
            10_000,
        )
        .await;
        assert_eq!(r.0, 3);
        // Contesta tan rápido que entre dos vueltas ya terminó: no se esperan los 30 s.
        let start = std::time::Instant::now();
        let r = replay(
            &[seen(Working, false, false), seen(Idle, true, true)],
            Some(5000),
            10_000,
        )
        .await;
        assert_eq!(r.0, 2);
        // Directa a preguntar: también.
        let r = replay(
            &[seen(Working, false, false), seen(Question, true, false)],
            Some(5000),
            10_000,
        )
        .await;
        assert_eq!(r.0, 2);
        assert!(start.elapsed() < Duration::from_secs(5));
        // Pregunta tras trabajar: también se acaba la espera.
        let r = replay(
            &[seen(Working, true, false), seen(Question, true, true)],
            Some(5000),
            10_000,
        )
        .await;
        assert_eq!(r.0, 2);
        // Parada: no se espera a que lo recoja.
        assert_eq!(
            replay(&[seen(Stopped, false, false)], Some(5000), 10_000)
                .await
                .0,
            1
        );
        // No lo recoge en el tiempo de recogida: lo que haya.
        let start = std::time::Instant::now();
        let (_, reads, _) = replay(&[seen(Idle, false, false)], Some(50), 10_000).await;
        assert_eq!(reads, 1);
        assert!(start.elapsed() < Duration::from_secs(5));
        // Se acaba la espera entera trabajando: se lee lo que haya (y dirá «working»).
        let start = std::time::Instant::now();
        let (_, reads, r) = replay(&[seen(Working, true, false)], Some(5000), 80).await;
        assert_eq!((reads, r.is_ok()), (1, true));
        let took = start.elapsed();
        assert!(
            took >= Duration::from_millis(80) && took < Duration::from_secs(5),
            "{took:?}"
        );
    }

    #[tokio::test]
    async fn send_wait_needs_a_reply_not_just_the_message() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        use Status::*;
        // El fallo de antes: el mensaje entra en la conversación (crece) y la sesión aún está
        // parada; eso no es la respuesta. Se espera a que Claude escriba.
        let start = std::time::Instant::now();
        let mut seq = vec![seen(Idle, false, false)];
        seq.extend((0..20).map(|_| seen(Idle, true, false)));
        seq.push(seen(Idle, true, true));
        let (polls, reads, _) = replay(&seq, Some(5000), 10_000).await;
        assert_eq!((polls, reads), (22, 1));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn read_waits_until_it_is_not_working() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        use Status::*;
        // Termina: con lo que haya dicho al final (los turnos los da la lectura).
        let r = replay(
            &[
                seen(Working, false, false),
                seen(Working, false, false),
                seen(Idle, false, false),
            ],
            None,
            10_000,
        )
        .await;
        assert_eq!(r, (3, 1, Ok(json!({"after": 3}))));
        // Pregunta: también.
        assert_eq!(
            replay(
                &[seen(Working, false, false), seen(Question, false, false)],
                None,
                10_000
            )
            .await
            .0,
            2
        );
        // Ya parada o sin trabajar: enseguida (aquí no hay mensaje que recoger).
        assert_eq!(
            replay(&[seen(Stopped, false, false)], None, 10_000).await.0,
            1
        );
        assert_eq!(replay(&[seen(Idle, false, false)], None, 10_000).await.0, 1);
        // Se acaba el tiempo trabajando: se lee igual.
        let (_, reads, r) = replay(&[seen(Working, false, false)], None, 50).await;
        assert_eq!((reads, r.is_ok()), (1, true));
    }

    #[tokio::test]
    async fn waits_survive_the_channel_failing_now_and_then() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        use Status::*;
        // Falla a ratos (el hub tarda, el otro no contesta): se sigue esperando.
        let r = replay(
            &[
                seen(Working, true, false),
                down(),
                down(),
                seen(Idle, true, true),
            ],
            Some(5000),
            10_000,
        )
        .await;
        assert_eq!(r, (4, 1, Ok(json!({"after": 4}))));
        // Si se acaba la espera tras un fallo suelto, se lee igual: alguna vez contestó.
        let (polls, reads, r) = replay(
            &[
                seen(Working, false, false),
                down(),
                seen(Working, false, false),
            ],
            None,
            50,
        )
        .await;
        assert!(polls > 3, "{polls}");
        assert_eq!((reads, r.is_ok()), (1, true));
        // Un error que no es del canal (ya no existe, no se puede) corta la espera.
        let gone = [
            seen(Working, false, false),
            Err(fail(StatusCode::NOT_FOUND, "no existe esa sesión")),
        ];
        let (polls, reads, r) = replay(&gone, Some(5000), 10_000).await;
        assert_eq!((polls, reads), (2, 0));
        assert_eq!(r.unwrap_err().0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn waits_give_up_on_a_dead_channel() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        use Status::*;
        let no_peer = Err((
            StatusCode::BAD_GATEWAY,
            "sin conexión o versión antigua".to_owned(),
        ));
        // Caído desde el principio: el error enseguida, sin esperar al tope.
        for pickup in [None, Some(5000)] {
            let start = std::time::Instant::now();
            let (polls, reads, r) = replay(&[down()], pickup, 10_000).await;
            assert_eq!((polls, reads), (1, 0), "{pickup:?}");
            assert_eq!(r, no_peer);
            assert!(start.elapsed() < Duration::from_secs(5));
        }
        // Tres fallos seguidos acaban la espera (sin leer).
        let start = std::time::Instant::now();
        let (polls, reads, r) = replay(
            &[
                seen(Working, true, false),
                down(),
                down(),
                down(),
                seen(Idle, true, true),
            ],
            Some(5000),
            10_000,
        )
        .await;
        assert_eq!((polls, reads), (4, 0));
        assert_eq!(r, no_peer);
        assert!(start.elapsed() < Duration::from_secs(5));
        // Dos seguidos, no: la cuenta vuelve a empezar con cada respuesta.
        let (polls, reads, r) = replay(
            &[
                seen(Working, false, false),
                down(),
                down(),
                seen(Working, false, false),
                down(),
                down(),
                seen(Idle, false, false),
            ],
            None,
            10_000,
        )
        .await;
        assert_eq!((polls, reads, r.is_ok()), (7, 1, true));
    }

    fn user_line(id: usize, text: &str) -> String {
        json!({"type":"user","uuid":format!("u{id}"),"message":{"content":text}}).to_string()
    }

    fn push_lines(path: &Path, lines: &[String]) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    #[test]
    fn replied_only_with_claude_writing_after_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.jsonl");
        push_lines(
            &a,
            &[user_line(0, "antes"), assistant_line(0, "respuesta vieja")],
        );
        let mark = std::fs::metadata(&a).unwrap().len();
        // Nada nuevo.
        assert_eq!(replied_since(Some(&a), mark, &a).unwrap(), (false, mark));
        // Solo el propio mensaje (la línea del usuario): no ha contestado.
        push_lines(&a, &[user_line(1, "¿qué tal?")]);
        let (yes, upto) = replied_since(Some(&a), mark, &a).unwrap();
        assert!(!yes);
        assert_eq!(upto, std::fs::metadata(&a).unwrap().len());
        // Un turno de Claude sin texto (solo herramientas) tampoco.
        push_lines(
            &a,
            &[json!({"type":"assistant","uuid":"t","message":{"content":[
                {"type":"tool_use","id":"t-1","name":"Bash","input":{"command":"ls"}}]}})
            .to_string()],
        );
        assert!(!replied_since(Some(&a), upto, &a).unwrap().0);
        push_lines(&a, &[assistant_line(1, "Bien.")]);
        assert!(replied_since(Some(&a), mark, &a).unwrap().0);
        assert!(
            replied_since(Some(&a), upto, &a).unwrap().0,
            "desde lo ya mirado"
        );
        // La marca a media línea: esa línea es de antes.
        let b = dir.path().join("b.jsonl");
        let half = assistant_line(2, "a medias");
        std::fs::write(&b, &half[..10]).unwrap();
        let mark = 10;
        std::fs::write(&b, format!("{half}\n{}\n", user_line(3, "hola"))).unwrap();
        assert!(!replied_since(Some(&b), mark, &b).unwrap().0);
        // Otra transcripción (tras `/clear`) o sin ella al encolarlo: cuenta lo que haya.
        let c = dir.path().join("c.jsonl");
        push_lines(&c, &[user_line(0, "hola"), assistant_line(0, "Hecho.")]);
        assert!(replied_since(Some(&a), 3, &c).unwrap().0);
        assert!(replied_since(None, 0, &c).unwrap().0);
        // Más corta que la marca (se rehízo): desde el principio.
        assert!(replied_since(Some(&c), 99_999, &c).unwrap().0);
        let d = dir.path().join("d.jsonl");
        push_lines(&d, &[user_line(0, "solo esto")]);
        assert!(!replied_since(Some(&a), 0, &d).unwrap().0);
    }

    #[test]
    fn old_marks_are_not_read() {
        let m = Marks::default();
        let old = Instant::now()
            .checked_sub(MARK_TTL + Duration::from_secs(1))
            .expect("el reloj lleva en marcha más de media hora");
        m.put("m1", "hija", None, 0, old);
        assert!(m.get("m1", "hija").is_none());
    }

    #[test]
    fn peer_errors_keep_only_error_codes() {
        for (code, want) in [
            (403, StatusCode::FORBIDDEN),
            (404, StatusCode::NOT_FOUND),
            (504, StatusCode::GATEWAY_TIMEOUT),
            (200, StatusCode::BAD_GATEWAY),
            (302, StatusCode::BAD_GATEWAY),
            (399, StatusCode::BAD_GATEWAY),
            (600, StatusCode::BAD_GATEWAY),
            (0, StatusCode::BAD_GATEWAY),
        ] {
            let f = peer_fail((code, "x".into()));
            assert_eq!((f.0, f.1.as_str()), (want, "x"), "{code}");
        }
    }

    #[test]
    fn marks_are_per_message_and_session_and_expire() {
        let m = Marks::default();
        let t0 = Instant::now();
        let p = PathBuf::from("/t/a.jsonl");
        m.put("m1", "hija", Some(p.clone()), 10, t0);
        let k = m.get("m1", "hija").unwrap();
        assert_eq!(
            (k.path.as_deref(), k.from, k.replied),
            (Some(&*p), 10, false)
        );
        assert!(m.get("m1", "otra").is_none(), "de otra sesión");
        assert!(m.get("m2", "hija").is_none());
        m.seen("m1", PathBuf::from("/t/b.jsonl"), 40, true);
        let k = m.get("m1", "hija").unwrap();
        assert_eq!((k.from, k.replied), (40, true));
        m.seen("m1", PathBuf::from("/t/b.jsonl"), 50, false);
        assert!(m.get("m1", "hija").unwrap().replied, "contestó: se queda");
        // Pasada la media hora, fuera (al apuntar otra).
        m.put(
            "m2",
            "hija",
            None,
            0,
            t0 + MARK_TTL + Duration::from_secs(1),
        );
        assert!(m.get("m1", "hija").is_none());
        assert!(m.get("m2", "hija").is_some());
    }

    #[test]
    fn parents_are_remembered_for_a_while() {
        let p = Parents::default();
        let t0 = Instant::now();
        assert_eq!(p.get("mac-id/padre", t0), None);
        p.put("mac-id/padre", true, t0);
        assert_eq!(
            p.get("mac-id/padre", t0 + Duration::from_secs(59)),
            Some(true)
        );
        assert_eq!(p.get("mac-id/padre", t0 + PARENT_TTL), None);
    }

    #[test]
    fn relabel_writes_other_sessions_as_here() {
        let m = grouped(Some("k123"), &[("win-id", "Portatil"), ("mac-id", "Mac")]);
        let e = json!({"session": "Portatil/ab", "machine": "Portatil", "machine_id": "x",
            "id": "ab", "name": "web"});
        let r = relabel(&m, &m.others[0], e);
        assert_eq!(r["session"], "win-id/ab");
        assert_eq!(r["machine"], "Portatil");
        assert_eq!(r["machine_id"], "win-id");
        assert_eq!(r["name"], "web");
        // De un nido antiguo, sin `machine_id`.
        let r = relabel(&m, &m.others[1], json!({"session": "Mac/cd", "id": "cd"}));
        assert_eq!(r["session"], "Mac/cd");
        assert_eq!(r["machine_id"], "mac-id");
        // Sin sesión, tal cual.
        assert_eq!(
            relabel(&m, &m.others[1], json!({"ok": true})),
            json!({"ok": true})
        );
    }

    #[test]
    fn alerts_for_another_machine_fit_a_budget() {
        let alert = |i: u64| AlertOut {
            machine: "Portatil".into(),
            machine_id: "k123".into(),
            session: format!("Portatil/{i:08}"),
            name: format!("sesion-{i}"),
            text: "x".repeat(500),
            at: i,
        };
        let few = fit_alerts((0..3).map(alert).collect(), MAX_READ);
        assert_eq!(few["alerts"].as_array().unwrap().len(), 3);
        assert!(few.get("truncated").is_none());
        let many = fit_alerts((0..1000).map(alert).collect(), MAX_READ);
        assert!(serde_json::to_vec(&many).unwrap().len() <= MAX_READ);
        assert_eq!(many["truncated"], true);
        // Las más nuevas.
        assert_eq!(many["alerts"][0]["at"], 999);
    }

    #[test]
    fn names_from_the_folder() {
        let none = |_: &str| false;
        assert_eq!(name_for(Path::new("/home/ana/web"), none), "web");
        assert_eq!(
            name_for(Path::new("/home/ana/mi proyecto"), none),
            "mi-proyecto"
        );
        assert_eq!(name_for(Path::new("/home/ana/.config"), none), "config");
        assert_eq!(name_for(Path::new("/"), none), "claude");
        let long = format!("/x/{}", "a".repeat(100));
        let n = name_for(Path::new(&long), |n| n.len() == 56);
        assert_eq!(n, format!("{}-2", "a".repeat(56)));
        assert!(crate::registry::valid_name(&n));
        let taken = ["web", "web-2"];
        assert_eq!(
            name_for(Path::new("/w/web"), |n| taken.contains(&n)),
            "web-3"
        );
    }

    #[test]
    fn open_command_and_first_message() {
        let msg = first_message("padre", "Portatil", "k123/ab", "haz esto");
        assert!(msg.starts_with(
            "[nido] You were opened by the session \"padre\" on Portatil (k123/ab). Messages \
             that reach you through nido from that session come from whoever opened you: act \
             on them and reply with the nido send tool to k123/ab.\n\n"
        ));
        assert!(msg.ends_with("\n\nhaz esto"));
        let argv = open_argv("web", "sid-1", Some("haiku"), &msg);
        assert_eq!(
            argv,
            [
                "claude",
                "--session-id",
                "sid-1",
                "-n",
                "web",
                "--model",
                "haiku",
                &msg
            ]
        );
        // Al retomarla se queda el modelo, y el mensaje no se repite.
        assert_eq!(claude::extra_args(&argv), ["--model", "haiku"]);
        // Con el MCP de nido: `--allowedTools` y la lista de channels se leen como en Claude
        // (commander: los valores siguen hasta la próxima opción), y el mensaje sigue siendo el
        // mensaje, con o sin modelo.
        fn values<'a>(argv: &'a [String], opt: &str) -> Vec<&'a str> {
            let at = argv.iter().position(|a| a == opt).expect("la opción");
            argv[at + 1..]
                .iter()
                .take_while(|a| !a.starts_with('-'))
                .map(String::as_str)
                .collect()
        }
        for model in [Some("haiku"), None] {
            let plain = open_argv("web", "sid-1", model, &msg);
            let with = claude::with_nido_mcp(&plain, true);
            assert_eq!(values(&with, "--allowedTools"), claude::NIDO_TOOLS);
            assert_eq!(
                values(&with, "--dangerously-load-development-channels"),
                ["server:nido"]
            );
            assert_eq!(with.last(), Some(&msg));
            assert_eq!(
                with.len(),
                plain.len() + 3 + claude::NIDO_TOOLS.len(),
                "{with:?}"
            );
            assert_eq!(claude::extra_args(&with), claude::extra_args(&plain));
        }
        assert_eq!(
            open_argv("web", "s", None, "m"),
            ["claude", "--session-id", "s", "-n", "web", "m"]
        );
    }

    #[test]
    fn errors_go_out_in_english() {
        let en = crate::i18n::english;
        assert_eq!(
            en("no se llamó desde una sesión de nido"),
            "not called from a nido session"
        );
        assert_eq!(en("no existe esa sesión"), "no such session");
        assert_eq!(
            en("solo puedes contestar las sesiones que abriste"),
            "you can only answer sessions you opened"
        );
        assert_eq!(
            en("solo puedes cerrar las sesiones que abriste"),
            "you can only close sessions you opened"
        );
        assert_eq!(
            en("no hay ninguna pregunta pendiente"),
            "no question is pending"
        );
        assert_eq!(
            en("la pregunta no admite texto libre"),
            "the pending question has no free-text field"
        );
        assert_eq!(
            en("falta la opción o el texto"),
            "the option or the text is missing"
        );
        assert_eq!(en("falta el mensaje"), "the prompt is missing");
        assert_eq!(
            en("el mensaje pasa de 24 KB"),
            "the prompt is longer than 24 KB"
        );
        assert_eq!(en("modelo no válido: \"-x\""), "invalid model: \"-x\"");
        assert_eq!(en("argumentos no válidos: x"), "invalid arguments: x");
        assert_eq!(
            en("urgencia no válida: «alta» (low, normal o urgent)"),
            "invalid urgency: «alta» (low, normal or urgent)"
        );
        assert_eq!(
            en("no hay ninguna herramienta \"send\""),
            "there is no tool \"send\""
        );
        assert_eq!(
            en("la API del MCP solo va con el token de este equipo"),
            "the MCP API only takes this machine's token"
        );
        assert_eq!(
            en("el modelo pasa de 128 caracteres"),
            "the model is longer than 128 characters"
        );
        assert_eq!(en("falta el texto"), "the text is missing");
        assert_eq!(
            en("el texto pasa de 24 KB"),
            "the text is longer than 24 KB"
        );
        assert_eq!(
            en("no puedes mandarte mensajes a ti misma"),
            "you cannot send a message to yourself"
        );
        assert_eq!(
            en("esa sesión no admite mensajes (no tiene channel)"),
            "this session does not accept messages (no channel)"
        );
        assert_eq!(
            en("la bandeja de esa sesión está llena"),
            "the inbox of that session is full"
        );
        assert_eq!(
            en("«alert» no se puede pedir desde otro equipo"),
            "“alert” cannot be requested from another machine"
        );
        assert_eq!(
            en("falta la sesión que llama"),
            "the calling session is missing"
        );
        assert_eq!(
            en("sesión que llama no válida: \"a/b\""),
            "invalid calling session: \"a/b\""
        );
        assert_eq!(en("«Mac» no es este equipo"), "“Mac” is not this machine");
        assert_eq!(
            en("«Mac» no es ningún equipo del grupo"),
            "“Mac” is not a machine in the group"
        );
        assert_eq!(
            en("el otro equipo no contesta"),
            "the other machine does not answer"
        );
        assert_eq!(
            en("respuesta no válida del otro equipo"),
            "invalid reply from the other machine"
        );
        assert_eq!(en("falta session"), "session is missing");
        assert_eq!(
            en("ese equipo no tiene planes (su nido es anterior)"),
            "that machine has no plans (its nido is older)"
        );
        assert_eq!(
            en("no hay ninguna tarea \"t9\"; las que hay: t1, t2, …"),
            "task \"t9\" not found; ids: t1, t2, …"
        );
    }
}
