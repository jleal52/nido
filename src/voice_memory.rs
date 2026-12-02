//! La memoria de la voz: las notas que apunta el agente («recuerda que…»), el resumen (o la
//! bitácora, si el resumen no llega) de las últimas llamadas. Se guarda en `voice-memory.json`, en
//! la carpeta de estado, y se copia a los demás equipos del grupo (ver «La copia», abajo): así,
//! Cuco tiene la misma memoria hable con el equipo que hable. (El handle para retomar una
//! conversación con Gemini no está aquí: lo guarda el hub.)
//!
//! El fichero es la memoria: cada operación lo lee, lo cambia y lo escribe entero (en un temporal
//! que se renombra), todo con el cerrojo tomado. Borrar el fichero no la borra si hay otros equipos
//! en el grupo (al juntar vuelve lo que tengan ellos): para eso, [`VoiceMemory::forget_all`]. Uno
//! que falte es una memoria vacía; uno que no se entienda se aparta como `voice-memory.json.bad`
//! (o `.bad.<ms>`, si ya hay uno) y la memoria empieza vacía; si no se puede apartar, es un error,
//! para que nada lo pise. Lo que se lee pasa por las mismas limpiezas y límites que lo que llega
//! por la API.
//!
//! **La copia.** Como el estado del grupo (`group.rs`), juntar dos memorias es quedarse, en cada
//! entrada, con la que gana, y da igual el orden en que se junten los equipos:
//! - **Las notas**, por id. Una nota no cambia después de apuntarse: su hora (`at`) es la de su
//!   último cambio. Borrarla deja una lápida (`forgotten`, `{id, at}`) con la hora del borrado,
//!   que gana a la nota; las lápidas duran [`FORGOTTEN_LIFE_MS`] y son [`MAX_FORGOTTEN`] como
//!   mucho. Los ids de las nuevas son al azar (de hasta nueve cifras), así que dos equipos no los
//!   repiten; los de un nido de antes (de contador: la nota 1 de un equipo y la de otro son
//!   distintas) se cambian al leerlos por unos que salen de su texto y su hora. Bajar a un nido
//!   de antes y volver a subir puede repetir notas: el de antes escribe el fichero sin `version`,
//!   y al volver se les cambia el id también a las nuevas (las de id al azar), que en los demás
//!   equipos siguen con el suyo; quedan dos de cada una, que se olvidan como cualquier otra.
//! - **Las llamadas**, por id: el resumen gana a la bitácora; entre dos del mismo tipo, la más
//!   nueva (y, a igual hora, el texto mayor, para que todos elijan la misma).
//! - **Los límites:** de lo que queda, las [`MAX_JOINED_NOTES`] notas (el doble de las que se
//!   pueden apuntar en un equipo: dos llenos que se juntan no pierden ninguna) y las [`MAX_CALLS`]
//!   llamadas más nuevas. Con más de [`MAX_NOTES`], aquí no se apunta otra hasta olvidar alguna.
//!
//! Va por el canal entre nidos (`e2e::MODE_PEER`, el método [`SYNC_METHOD`]): quien pide manda lo
//! que tiene en resumen (ids y horas, [`Digest`]) y lo que el otro no tiene; el otro lo junta y
//! contesta con lo suyo que falta y su resumen. Como la memoria entera no cabe en un mensaje
//! (65535 bytes), va en vueltas de [`ITEM_BUDGET`] bytes como mucho (ver [`sync_with`]). Un nido
//! de antes contesta con un error: con él no se copia nada, y no se toca nada.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::watch;

/// Las notas que se pueden apuntar aquí: con estas, `add_note` da `Full` (409).
pub const MAX_NOTES: usize = 50;
/// Las que puede haber como mucho tras juntar con otros equipos: dos llenos que se juntan no
/// pierden ninguna. Si aun así sobran, se van las más viejas, y se apunta en el registro.
pub const MAX_JOINED_NOTES: usize = 2 * MAX_NOTES;
pub const MAX_NOTE: usize = 300;
pub const MAX_CALLS: usize = 20;
pub const MAX_CALL_TEXT: usize = 4000;
pub const MAX_CALL_ID: usize = 64;
/// El id más alto de una nota: 2^53 − 1, el entero más grande que JavaScript y Dart (en la web)
/// guardan exacto.
pub const MAX_NOTE_ID: u64 = (1 << 53) - 1;
/// Los ids de las notas nuevas (y los de las de un nido de antes) van de 1 a `NOTE_ID_SPACE − 1`:
/// hasta nueve cifras, para que el modelo de voz los copie bien de `notas` a `olvidar`, y bastantes
/// para que dos equipos que apuntan a la vez no repitan uno.
pub const NOTE_ID_SPACE: u64 = 1_000_000_000;
const DAY_MS: u64 = 24 * 3600 * 1000;
/// Lo que dura la lápida de una nota borrada: lo que tarda en llegar a todos los equipos.
pub const FORGOTTEN_LIFE_MS: u64 = 30 * DAY_MS;
/// Cuántas lápidas se guardan como mucho (las más nuevas).
pub const MAX_FORGOTTEN: usize = 200;
/// Lo más que se acepta por delante de nuestro reloj en lo que llega: con una hora del futuro
/// lejano, una nota o una llamada ganaría al juntar para siempre.
const FUTURE_MS: u64 = DAY_MS;
/// El método del canal entre nidos con el que se juntan las memorias.
pub const SYNC_METHOD: &str = "voice_memory";
/// Lo más que ocupan, en JSON, las notas, lápidas y llamadas de un mensaje: con el resumen (unos
/// 12 KB como mucho), cabe en un mensaje del canal. Una llamada sola, la más larga, son unos 16 KB.
pub const ITEM_BUDGET: usize = 32 * 1024;
/// Cuántas vueltas como mucho en cada [`sync_with`]: una memoria llena, la más larga, va en unas
/// 10; lo que quede, en la siguiente.
const MAX_ROUNDS: usize = 16;
/// La versión del fichero. Sin ella (un nido de antes), los ids de las notas son de contador y se
/// cambian al leerlo (ver [`legacy_id`]).
const VERSION: u32 = 2;

const FILE: &str = "voice-memory.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub id: u64,
    pub text: String,
    /// ms desde 1970: cuándo se apuntó (una nota no cambia: es su último cambio).
    pub at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallKind {
    /// El que hace Gemini al colgar.
    #[serde(rename = "resumen")]
    Resumen,
    /// La de respaldo: lo que se dijo y se hizo, apuntado por la web o la app durante la llamada.
    #[serde(rename = "bitácora", alias = "bitacora")]
    Bitacora,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    /// ms desde 1970: la última vez que se guardó.
    pub at: u64,
    pub kind: CallKind,
    pub text: String,
}

impl Call {
    /// Lo que decide cuál gana al juntar dos con el mismo id: el resumen a la bitácora y, si no,
    /// la más nueva (a igual hora, el texto mayor: todos eligen la misma).
    fn rank(&self) -> (bool, u64, &str) {
        (self.kind == CallKind::Resumen, self.at, &self.text)
    }
}

/// Un id con su hora: una lápida (`at`, cuándo se borró la nota) o, en un [`Digest`], una nota
/// (con `h`, el [`text_hash`] de su texto).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub id: u64,
    pub at: u64,
    /// El hash corto del texto (en una lápida, 0, y no va).
    #[serde(default, skip_serializing_if = "is_zero32")]
    pub h: u32,
}

impl Stamp {
    fn gone(id: u64, at: u64) -> Self {
        Stamp { id, at, h: 0 }
    }
}

/// Lo que se enseña de la memoria.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub notes: Vec<Note>,
    pub calls: Vec<Call>,
}

/// El fichero.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Data {
    notes: Vec<Note>,
    calls: Vec<Call>,
    /// Las lápidas de las notas borradas.
    forgotten: Vec<Stamp>,
    /// Cuándo se olvidó todo (ms; 0, nunca): lo de esa hora o antes (notas, llamadas y lápidas)
    /// se va, también lo que llegue después de otro equipo. Se junta quedándose con la más nueva.
    cleared_at: u64,
    /// [`VERSION`]. Va lo último: un fichero que sea una lista (`[1]`) no se entiende, como antes.
    version: u32,
}

/// Una llamada en un [`Digest`]: sin el texto.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallStamp {
    pub id: String,
    pub at: u64,
    pub kind: CallKind,
    /// El [`text_hash`] de su texto.
    #[serde(default)]
    pub h: u32,
}

/// Lo que tiene una memoria, sin los textos: con él, el otro equipo sabe qué le falta.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Digest {
    pub notes: Vec<Stamp>,
    pub forgotten: Vec<Stamp>,
    pub calls: Vec<CallStamp>,
    /// Cuándo se olvidó todo (0, nunca).
    #[serde(skip_serializing_if = "is_zero")]
    pub cleared: u64,
}

/// Las entradas que se mandan a otro equipo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Items {
    pub notes: Vec<Note>,
    pub forgotten: Vec<Stamp>,
    pub calls: Vec<Call>,
    /// Cuándo se olvidó todo, si el otro no lo sabe (0, nada).
    #[serde(skip_serializing_if = "is_zero")]
    pub cleared: u64,
}

impl Items {
    fn is_empty(&self) -> bool {
        self.notes.is_empty()
            && self.forgotten.is_empty()
            && self.calls.is_empty()
            && self.cleared == 0
    }
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn is_zero32(n: &u32) -> bool {
    *n == 0
}

/// Un hash corto del texto, para el [`Digest`]: con la misma id y la misma hora, dos textos
/// distintos (un fichero tocado a mano, o una colisión) se ven y se juntan como al juntar.
fn text_hash(text: &str) -> u32 {
    use sha2::Digest as _;
    let d = sha2::Sha256::digest(text.as_bytes());
    u32::from_be_bytes([d[0], d[1], d[2], d[3]])
}

/// Lo que pide un equipo (`params` de [`SYNC_METHOD`]): lo que tiene y lo que le da al otro.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncRequest {
    #[serde(default)]
    pub have: Digest,
    #[serde(default)]
    pub items: Items,
}

/// Lo que contesta: lo que tiene (ya junto con lo que le dieron), lo suyo que le falta a quien
/// pide y, si no cupo todo, `more`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReply {
    pub have: Digest,
    #[serde(default)]
    pub items: Items,
    #[serde(default)]
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryError {
    EmptyNote,
    /// Ya hay [`MAX_NOTES`] (la API lo da como 409).
    Full,
    EmptyText,
    BadCallId,
    Read(String),
    Save(String),
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MemoryError::EmptyNote => f.write_str("la nota está vacía"),
            MemoryError::Full => write!(f, "hay {MAX_NOTES} notas: olvida alguna"),
            MemoryError::EmptyText => f.write_str("el texto está vacío"),
            MemoryError::BadCallId => write!(
                f,
                "id de llamada no válido: de 1 a {MAX_CALL_ID} caracteres entre A-Z, a-z, 0-9, '_' y '-'"
            ),
            MemoryError::Read(e) => write!(f, "no se pudo leer la memoria: {e}"),
            MemoryError::Save(e) => write!(f, "no se pudo guardar la memoria: {e}"),
        }
    }
}

impl std::error::Error for MemoryError {}

/// Que falte el fichero o su carpeta no es un error: la memoria está vacía.
fn missing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Sin espacios a los lados y como mucho `max` caracteres (no bytes: no parte una letra).
fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    match s.char_indices().nth(max) {
        Some((at, _)) => s[..at].trim_end().to_string(),
        None => s.to_string(),
    }
}

/// Los últimos `max` caracteres de `s`, desde el principio de una línea: si el corte cae a
/// media línea, lo que queda de ella se tira (si hay otra detrás). Sin espacios al principio.
fn tail(s: &str, max: usize) -> &str {
    let skip = s.chars().count().saturating_sub(max);
    if skip == 0 {
        return s;
    }
    let at = s.char_indices().nth(skip).map_or(s.len(), |(at, _)| at);
    let mut rest = &s[at..];
    if !s[..at].ends_with('\n')
        && let Some(nl) = rest.find('\n')
    {
        rest = &rest[nl + 1..];
    }
    rest.trim_start()
}

/// Una nota es una línea: los saltos de línea y los tabuladores pasan a espacios, y el resto de
/// caracteres de control (C0 y C1, como en el pegado de `prompt.rs`) se quitan. Recortada a
/// [`MAX_NOTE`].
fn note_text(text: &str) -> String {
    let line: String = text
        .replace("\r\n", " ")
        .chars()
        .filter_map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                c.is_whitespace().then_some(' ')
            } else {
                Some(c)
            }
        })
        .collect();
    clip(&line, MAX_NOTE)
}

/// El texto de una llamada (la bitácora tiene varias líneas): sin caracteres de control salvo
/// los saltos de línea, que quedan como `\n`, y los demás espacios (tabuladores, U+0085), que
/// pasan a espacios. Si pasa de [`MAX_CALL_TEXT`], el final: en la bitácora, lo último es lo que
/// importa.
fn call_text(text: &str) -> String {
    let clean: String = text
        .replace("\r\n", "\n")
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\u{2028}' | '\u{2029}' => Some('\n'),
            c if c.is_control() => c.is_whitespace().then_some(' '),
            c => Some(c),
        })
        .collect();
    tail(clean.trim(), MAX_CALL_TEXT).to_string()
}

fn check_call_id(id: &str) -> Result<(), MemoryError> {
    let ok = (1..=MAX_CALL_ID).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(MemoryError::BadCallId)
    }
}

/// Se queda con los de `v` que digan `keep` (uno por elemento, en orden).
fn retain_marked<T>(v: &mut Vec<T>, keep: &[bool]) {
    let mut keep = keep.iter();
    v.retain(|_| keep.next().copied().unwrap_or(true));
}

/// De las notas con el mismo id, la última.
fn last_of_each(notes: &mut Vec<Note>) {
    let mut seen = HashSet::new();
    let mut keep: Vec<bool> = notes.iter().rev().map(|n| seen.insert(n.id)).collect();
    keep.reverse();
    retain_marked(notes, &keep);
}

/// El id de una nota de un nido de antes (de contador: el 1 de un equipo no es el 1 de otro):
/// `SHA-256("nido-voice-note" || at || texto)`, entre 1 y `NOTE_ID_SPACE − 1`. Sale igual cada
/// vez que se lee el fichero (leer no escribe) y en cualquier equipo con la misma nota.
fn legacy_id(n: &Note) -> u64 {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    h.update(b"nido-voice-note\0");
    h.update(n.at.to_be_bytes());
    h.update(n.text.as_bytes());
    let d = h.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&d[..8]);
    u64::from_be_bytes(first) % (NOTE_ID_SPACE - 1) + 1
}

/// Un id al azar para una nota nueva (0 si no hay azar: no vale y se pide otro).
fn random_id() -> u64 {
    let mut b = [0u8; 8];
    match getrandom::fill(&mut b) {
        Ok(()) => u64::from_le_bytes(b) % (NOTE_ID_SPACE - 1) + 1,
        Err(_) => 0,
    }
}

/// Lo que se lee del fichero (o queda tras juntar), con las mismas limpiezas y límites que lo que
/// llega por la API: uno tocado a mano no saca por `get` textos largos, caracteres de control, ids
/// de nota que la web no guarda exactos (ni el 0: van desde 1) ni ids repetidos (de una nota, la última; de una llamada,
/// la que gana al juntar). Las lápidas viejas se van, y las notas con lápida también. De lo que
/// sobre, se quedan las [`MAX_JOINED_NOTES`] notas y las [`MAX_CALLS`] llamadas más nuevas. Todo en orden de hora (y de id): dos
/// equipos con lo mismo lo tienen igual. Lo de más de [`FUTURE_MS`] por delante de `now` se va,
/// como si llegara de otro equipo (`merge_items`): con el reloj vuelto atrás, una nota del futuro
/// ganaría al juntar para siempre, y el otro equipo no la querría.
fn tidy(data: Data, now: u64) -> Data {
    tidy_counting(data, now).0
}

/// Como [`tidy`], y cuántas notas se tiraron por pasar de [`MAX_JOINED_NOTES`].
fn tidy_counting(mut data: Data, now: u64) -> (Data, usize) {
    let horizon = now.saturating_add(FUTURE_MS);
    data.notes.retain_mut(|n| {
        n.text = note_text(&n.text);
        !n.text.is_empty() && (1..=MAX_NOTE_ID).contains(&n.id) && n.at <= horizon
    });
    last_of_each(&mut data.notes);
    if data.version < VERSION {
        for n in &mut data.notes {
            n.id = legacy_id(n);
        }
        last_of_each(&mut data.notes);
        data.version = VERSION;
    }
    if data.cleared_at > horizon {
        data.cleared_at = 0;
    }
    let cleared = data.cleared_at;
    data.notes.retain(|n| n.at > cleared);
    data.calls.retain(|c| c.at > cleared);
    data.forgotten.retain(|f| f.at > cleared);

    let mut gone: BTreeMap<u64, u64> = BTreeMap::new();
    for f in &data.forgotten {
        if (1..=MAX_NOTE_ID).contains(&f.id)
            && f.at.saturating_add(FORGOTTEN_LIFE_MS) >= now
            && f.at <= horizon
        {
            let at = gone.entry(f.id).or_insert(f.at);
            *at = (*at).max(f.at);
        }
    }
    data.notes
        .retain(|n| gone.get(&n.id).is_none_or(|&at| at < n.at));
    data.notes.sort_by_key(|n| (n.at, n.id));
    let dropped = data.notes.len().saturating_sub(MAX_JOINED_NOTES);
    data.notes.drain(..dropped);
    data.forgotten = gone
        .into_iter()
        .map(|(id, at)| Stamp::gone(id, at))
        .collect();
    data.forgotten.sort_by_key(|f| (f.at, f.id));
    let extra = data.forgotten.len().saturating_sub(MAX_FORGOTTEN);
    data.forgotten.drain(..extra);

    data.calls.retain_mut(|c| {
        c.text = call_text(&c.text);
        !c.text.is_empty() && check_call_id(&c.id).is_ok() && c.at <= horizon
    });
    let mut best: HashMap<&str, usize> = HashMap::new();
    for (i, c) in data.calls.iter().enumerate() {
        let b = best.entry(c.id.as_str()).or_insert(i);
        if c.rank() > data.calls[*b].rank() {
            *b = i;
        }
    }
    let mut keep = vec![false; data.calls.len()];
    for i in best.into_values() {
        keep[i] = true;
    }
    retain_marked(&mut data.calls, &keep);
    data.calls.sort_by(|a, b| (a.at, &a.id).cmp(&(b.at, &b.id)));
    let extra = data.calls.len().saturating_sub(MAX_CALLS);
    data.calls.drain(..extra);
    (data, dropped)
}

/// Junta en `data` lo que llega de otro equipo. Pasa por las mismas limpiezas (`tidy`), y lo de
/// más de [`FUTURE_MS`] por delante de `now` no entra. Devuelve si cambió algo.
fn merge_items(data: &mut Data, items: Items, now: u64) -> bool {
    let before = data.clone();
    let horizon = now.saturating_add(FUTURE_MS);
    if items.cleared <= horizon {
        data.cleared_at = data.cleared_at.max(items.cleared);
    }
    data.forgotten
        .extend(items.forgotten.into_iter().filter(|f| f.at <= horizon));
    for mut n in items.notes {
        n.text = note_text(&n.text);
        if n.at > horizon || n.text.is_empty() || !(1..=MAX_NOTE_ID).contains(&n.id) {
            continue;
        }
        match data.notes.iter_mut().find(|c| c.id == n.id) {
            Some(cur) if (n.at, &n.text) > (cur.at, &cur.text) => *cur = n,
            Some(_) => {}
            None => data.notes.push(n),
        }
    }
    for mut c in items.calls {
        c.text = call_text(&c.text);
        if c.at > horizon || c.text.is_empty() || check_call_id(&c.id).is_err() {
            continue;
        }
        match data.calls.iter_mut().find(|cur| cur.id == c.id) {
            Some(cur) if c.rank() > cur.rank() => *cur = c,
            Some(_) => {}
            None => data.calls.push(c),
        }
    }
    let (tidied, dropped) = tidy_counting(std::mem::take(data), now);
    *data = tidied;
    if dropped > 0 {
        eprintln!(
            "nido: al juntar la memoria de la voz con otro equipo pasa de {MAX_JOINED_NOTES} \
             notas: se olvidan las {dropped} más viejas"
        );
    }
    *data != before
}

fn digest(data: &Data) -> Digest {
    Digest {
        notes: data
            .notes
            .iter()
            .map(|n| Stamp {
                id: n.id,
                at: n.at,
                h: text_hash(&n.text),
            })
            .collect(),
        forgotten: data.forgotten.clone(),
        calls: data
            .calls
            .iter()
            .map(|c| CallStamp {
                id: c.id.clone(),
                at: c.at,
                kind: c.kind,
                h: text_hash(&c.text),
            })
            .collect(),
        cleared: data.cleared_at,
    }
}

/// Lo de `data` que gana a lo que tiene el otro (`theirs`): lo que le falta o tiene más viejo, o
/// con la misma hora y otro texto (el que gane lo decide quien lo junta, como al juntar).
/// Lo que él tiraría al juntar (una nota o una llamada más vieja que todas las suyas, si ya está
/// lleno) no va, ni las lápidas a punto de caducar, ni lo de más de [`FUTURE_MS`] por delante de
/// nuestro reloj: si no, se mandaría en cada vuelta.
fn ahead(data: &Data, theirs: &Digest, now: u64) -> Items {
    let horizon = now.saturating_add(FUTURE_MS);
    let notes: HashMap<u64, (u64, u32)> =
        theirs.notes.iter().map(|s| (s.id, (s.at, s.h))).collect();
    let gone: HashMap<u64, u64> = theirs.forgotten.iter().map(|s| (s.id, s.at)).collect();
    let calls: HashMap<&str, ((bool, u64), u32)> = theirs
        .calls
        .iter()
        .map(|c| (c.id.as_str(), ((c.kind == CallKind::Resumen, c.at), c.h)))
        .collect();
    let oldest_note = (theirs.notes.len() >= MAX_JOINED_NOTES)
        .then(|| theirs.notes.iter().map(|s| (s.at, s.id)).min())
        .flatten();
    let oldest_call = (theirs.calls.len() >= MAX_CALLS)
        .then(|| theirs.calls.iter().map(|c| (c.at, c.id.as_str())).min())
        .flatten();
    let fresh = |at: u64| at.saturating_add(FORGOTTEN_LIFE_MS - DAY_MS) >= now;
    Items {
        forgotten: data
            .forgotten
            .iter()
            .filter(|f| fresh(f.at) && f.at <= horizon && !gone.contains_key(&f.id))
            .copied()
            .collect(),
        notes: data
            .notes
            .iter()
            .filter(|n| {
                n.at <= horizon
                    && gone.get(&n.id).is_none_or(|&at| at < n.at)
                    && notes
                        .get(&n.id)
                        .is_none_or(|&(at, h)| at < n.at || (at == n.at && h != text_hash(&n.text)))
                    && (notes.contains_key(&n.id) || oldest_note.is_none_or(|o| (n.at, n.id) > o))
            })
            .cloned()
            .collect(),
        calls: data
            .calls
            .iter()
            .filter(|c| c.at <= horizon)
            .filter(|c| match calls.get(c.id.as_str()) {
                Some(&(rank, h)) => {
                    let mine = (c.kind == CallKind::Resumen, c.at);
                    mine > rank || (mine == rank && h != text_hash(&c.text))
                }
                None => oldest_call.is_none_or(|o| (c.at, c.id.as_str()) > o),
            })
            .cloned()
            .collect(),
        cleared: if data.cleared_at > theirs.cleared && data.cleared_at <= horizon {
            data.cleared_at
        } else {
            0
        },
    }
}

/// Lo que cabe de `items` en [`ITEM_BUDGET`] bytes de JSON: primero las lápidas, luego las notas
/// y las llamadas, de las más nuevas a las más viejas. Con `true` si no cupo todo.
fn fit(items: Items) -> (Items, bool) {
    let mut room = ITEM_BUDGET;
    let mut left = false;
    let mut take = |len: usize| {
        let len = len + 1;
        if len <= room {
            room -= len;
            true
        } else {
            left = true;
            false
        }
    };
    let mut out = Items {
        cleared: items.cleared,
        ..Items::default()
    };
    for f in items.forgotten.into_iter().rev() {
        if take(json_len(&f)) {
            out.forgotten.push(f);
        }
    }
    for n in items.notes.into_iter().rev() {
        if take(json_len(&n)) {
            out.notes.push(n);
        }
    }
    for c in items.calls.into_iter().rev() {
        if take(json_len(&c)) {
            out.calls.push(c);
        }
    }
    (out, left)
}

/// Lo que ocupa algo en JSON, para [`fit`].
fn json_len<T: Serialize>(v: &T) -> usize {
    serde_json::to_vec(v).map_or(usize::MAX - 1, |v| v.len())
}

/// La memoria de la voz de una carpeta de estado. Tiene que haber una sola por carpeta (la de
/// `AppState`, en un `Arc`): el cerrojo es de la instancia, así que dos (o dos procesos con la
/// misma carpeta) podrían pisarse los cambios, como los planes (`plan.rs`).
pub struct VoiceMemory {
    path: PathBuf,
    now: Box<dyn Fn() -> u64 + Send + Sync>,
    /// De dónde salen los ids de las notas nuevas (al azar; en las pruebas, los que se digan).
    ids: Box<dyn Fn() -> u64 + Send + Sync>,
    /// Pone en fila las operaciones.
    lock: Mutex<()>,
    /// Sube con cada cambio de aquí (no con lo que llega de otro equipo): hay que mandarlo.
    revision: watch::Sender<u64>,
}

impl VoiceMemory {
    pub fn new(state_dir: PathBuf) -> Self {
        Self::with_clock(state_dir, crate::oauth::now_ms)
    }

    /// Con otro reloj (ms desde 1970), para las pruebas.
    pub fn with_clock(state_dir: PathBuf, now: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        VoiceMemory {
            path: state_dir.join(FILE),
            now: Box::new(now),
            ids: Box::new(random_id),
            lock: Mutex::new(()),
            revision: watch::Sender::new(0),
        }
    }

    /// Con los ids de las notas nuevas que diga `ids` (si sale uno cogido o fuera de rango, se
    /// pide otro), para las pruebas.
    #[cfg(test)]
    fn with_ids(mut self, ids: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        self.ids = Box::new(ids);
        self
    }

    /// Avisa de cada cambio hecho aquí (por la API): el valor es la revisión, que solo sube. Lo
    /// que llega de otro equipo al juntar no se avisa: ese equipo ya lo manda a los demás.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    /// Lee el fichero (con el cerrojo tomado). Si falta, la memoria está vacía; si no se
    /// entiende, se aparta como `voice-memory.json.bad` (o `.bad.<ms>`, si ya hay uno: no se
    /// pisa) para mirarlo, y está vacía. Si no se puede leer (permisos, un fallo del disco) o no
    /// se puede apartar, es el error: así no se pisa.
    fn load(&self) -> Result<Data, String> {
        let bytes = match std::fs::read(&self.path) {
            Ok(b) => Some(b),
            Err(e) if missing(&e) => None,
            Err(e) => return Err(e.to_string()),
        };
        let parsed = bytes.map(|b| serde_json::from_slice::<Data>(&b));
        match parsed {
            None => Ok(Data {
                version: VERSION,
                ..Data::default()
            }),
            Some(Ok(d)) => Ok(tidy(d, (self.now)())),
            Some(Err(e)) => {
                let aside = self.set_aside();
                let name = aside.0.file_name().unwrap_or_default().to_string_lossy();
                if let Err(re) = aside.1 {
                    return Err(format!(
                        "no se entiende ({e}) y no se pudo apartar como {name}: {re}"
                    ));
                }
                eprintln!(
                    "nido: la memoria de la voz no se entiende ({e}): apartada como {name}; se \
                     empieza vacía"
                );
                Ok(Data {
                    version: VERSION,
                    ..Data::default()
                })
            }
        }
    }

    /// Aparta el fichero que no se entiende: como `voice-memory.json.bad` o, si ya hay uno,
    /// `voice-memory.json.bad.<ms>`. Si ese también está (o no se puede mirar), no se pisa: error.
    fn set_aside(&self) -> (PathBuf, io::Result<()>) {
        let taken = |p: &PathBuf| !matches!(std::fs::symlink_metadata(p), Err(e) if missing(&e));
        let mut bad = self.path.with_extension("json.bad");
        if taken(&bad) {
            bad = self
                .path
                .with_extension(format!("json.bad.{}", (self.now)()));
        }
        let moved = if taken(&bad) {
            Err(io::Error::from(io::ErrorKind::AlreadyExists))
        } else {
            std::fs::rename(&self.path, &bad)
        };
        (bad, moved)
    }

    /// Escribe en un temporal y lo renombra: nunca queda una memoria a medias.
    fn write(&self, data: &Data) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(data).map_err(io::Error::other)?;
        let written = (|| {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            let mut f = crate::sys::private(&mut opts).open(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    /// Lee, cambia con `f` (que dice qué devolver y si cambió algo) y, si cambió, escribe (con
    /// las limpiezas y límites de `tidy`). Todo con el cerrojo tomado. Devuelve también la
    /// memoria como queda y si cambió.
    fn change_full<T>(
        &self,
        f: impl FnOnce(&mut Data, u64) -> Result<(T, bool), MemoryError>,
    ) -> Result<(T, Data, bool), MemoryError> {
        let _one = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut data = self.load().map_err(MemoryError::Read)?;
        let now = (self.now)();
        let (out, changed) = f(&mut data, now)?;
        if changed {
            data = tidy(data, now);
            self.write(&data)
                .map_err(|e| MemoryError::Save(e.to_string()))?;
        }
        Ok((out, data, changed))
    }

    /// Un cambio hecho aquí: si cambió algo, se avisa (ver `subscribe`).
    fn change<T>(
        &self,
        f: impl FnOnce(&mut Data, u64) -> Result<(T, bool), MemoryError>,
    ) -> Result<T, MemoryError> {
        let (out, _, changed) = self.change_full(f)?;
        if changed {
            self.revision.send_modify(|r| *r += 1);
        }
        Ok(out)
    }

    /// Lo que hay (`Read` si el fichero no se puede leer).
    pub fn get(&self) -> Result<Snapshot, MemoryError> {
        let data = self.read()?;
        Ok(Snapshot {
            notes: data.notes,
            calls: data.calls,
        })
    }

    fn read(&self) -> Result<Data, MemoryError> {
        let _one = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        self.load().map_err(MemoryError::Read)
    }

    /// Apunta una nota: el id que le toca, uno al azar que no tenga ninguna nota ni lápida. Si
    /// no sale ninguno libre (solo en las pruebas), `Full`.
    pub fn add_note(&self, text: &str) -> Result<u64, MemoryError> {
        let text = note_text(text);
        if text.is_empty() {
            return Err(MemoryError::EmptyNote);
        }
        self.change(|data, now| {
            if data.notes.len() >= MAX_NOTES {
                return Err(MemoryError::Full);
            }
            let taken: HashSet<u64> = data
                .notes
                .iter()
                .map(|n| n.id)
                .chain(data.forgotten.iter().map(|f| f.id))
                .collect();
            let id = (0..64)
                .map(|_| (self.ids)())
                .find(|id| (1..NOTE_ID_SPACE).contains(id) && !taken.contains(id))
                .ok_or(MemoryError::Full)?;
            // Después de olvidarlo todo, aunque sea en el mismo milisegundo.
            let at = now.max(data.cleared_at.saturating_add(1));
            data.notes.push(Note { id, text, at });
            Ok((id, true))
        })
    }

    /// Borra una nota (deja su lápida, para los demás equipos): `false` si no había ninguna con
    /// ese id.
    pub fn delete_note(&self, id: u64) -> Result<bool, MemoryError> {
        self.change(|data, now| {
            let Some(i) = data.notes.iter().position(|n| n.id == id) else {
                return Ok((false, false));
            };
            let n = data.notes.remove(i);
            data.forgotten.push(Stamp::gone(id, now.max(n.at)));
            Ok((true, true))
        })
    }

    /// Guarda el resumen o la bitácora de la llamada `id`: sustituye el que hubiera con ese id
    /// (y pasa a ser la más nueva: con una hora posterior a la suya, aunque el reloj haya ido
    /// hacia atrás, para que gane al juntar), salvo una bitácora sobre un resumen, que no se
    /// guarda (es la de cada 30 s, que llega tarde). Si pasan de [`MAX_CALLS`], se tira la más
    /// vieja por la hora, sin contar la que se acaba de guardar.
    ///
    /// Una llamada nueva lleva la hora del reloj: si fue hacia atrás, puede ser más vieja que las
    /// que hay. Aquí se queda (no se tira la que se acaba de guardar), pero al juntar con otro
    /// equipo, o al leer un fichero con más de [`MAX_CALLS`], cuenta su hora: es la primera que se
    /// va. Y lo de más de un día por delante del reloj se va al leer (ver `tidy`).
    pub fn put_call(&self, id: &str, kind: CallKind, text: &str) -> Result<(), MemoryError> {
        check_call_id(id)?;
        let text = call_text(text);
        if text.is_empty() {
            return Err(MemoryError::EmptyText);
        }
        self.change(|data, now| {
            let mut at = now.max(data.cleared_at.saturating_add(1));
            if let Some(i) = data.calls.iter().position(|c| c.id == id) {
                if data.calls[i].kind == CallKind::Resumen && kind == CallKind::Bitacora {
                    return Ok(((), false));
                }
                at = at.max(data.calls[i].at.saturating_add(1));
                data.calls.remove(i);
            }
            data.calls.push(Call {
                id: id.to_string(),
                at,
                kind,
                text,
            });
            while data.calls.len() > MAX_CALLS {
                // La más vieja por la hora, sin contar la que se acaba de guardar (por si el
                // reloj fue hacia atrás: aquí se queda, pero al juntar cuenta su hora y será la
                // primera en irse); a igual hora, la primera.
                let rest = &data.calls[..data.calls.len() - 1];
                let Some((oldest, _)) = rest.iter().enumerate().min_by_key(|(_, c)| c.at) else {
                    break;
                };
                data.calls.remove(oldest);
            }
            Ok(((), true))
        })
    }

    /// Lo olvida todo: las notas, las llamadas y las lápidas, aquí y, al juntar, en los demás
    /// equipos del grupo (también lo que traiga después uno que aún no se había enterado). Lo que
    /// se apunte después se queda.
    pub fn forget_all(&self) -> Result<(), MemoryError> {
        self.change(|data, now| {
            let newest = data
                .notes
                .iter()
                .map(|n| n.at)
                .chain(data.calls.iter().map(|c| c.at))
                .chain(data.forgotten.iter().map(|f| f.at))
                .max()
                .unwrap_or(0);
            let cleared = data.cleared_at.max(now).max(newest);
            let changed = cleared != data.cleared_at;
            data.cleared_at = cleared;
            data.notes.clear();
            data.calls.clear();
            data.forgotten.clear();
            Ok(((), changed))
        })
    }

    /// Junta lo que llega de otro equipo (sin avisar: ver `subscribe`). Devuelve la memoria como
    /// queda y si cambió.
    fn take(&self, items: Items) -> Result<(Data, bool), MemoryError> {
        let ((), data, changed) =
            self.change_full(|data, now| Ok(((), merge_items(data, items, now))))?;
        Ok((data, changed))
    }

    /// Lo que se pide a otro equipo: lo que hay y, si ya se sabe lo que tiene él (`theirs`), lo
    /// que le falta (lo que quepa).
    fn offer(&self, theirs: Option<&Digest>) -> Result<SyncRequest, MemoryError> {
        let data = self.read()?;
        let items = match theirs {
            Some(t) => fit(ahead(&data, t, (self.now)())).0,
            None => Items::default(),
        };
        Ok(SyncRequest {
            have: digest(&data),
            items,
        })
    }

    /// Lo que contesta este equipo cuando otro le pide juntar ([`SYNC_METHOD`]): junta lo que le
    /// da y le devuelve lo que tiene y lo suyo que le falta (lo que quepa; si no cupo todo,
    /// `more`).
    pub fn answer(&self, req: SyncRequest) -> Result<SyncReply, MemoryError> {
        let (data, _) = self.take(req.items)?;
        let (items, more) = fit(ahead(&data, &req.have, (self.now)()));
        Ok(SyncReply {
            have: digest(&data),
            items,
            more,
        })
    }
}

/// Cómo fue juntar con otro equipo ([`sync_with`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncOutcome {
    /// Si se aprendió algo, aunque luego fallara una vuelta: hay que mandarlo a los demás.
    pub learned: bool,
    /// Lo que falló, si falló algo: el otro no contesta, no conoce la copia (un nido de antes) o
    /// contesta algo que no se entiende. Lo que ya se juntó se queda; lo demás, en la siguiente.
    pub error: Option<String>,
}

/// Junta la memoria con la de otro equipo: `exchange` le lleva la petición ([`SyncRequest`], los
/// `params` de [`SYNC_METHOD`]) y trae lo que conteste ([`SyncReply`]). Va en vueltas hasta que
/// ninguno de los dos tiene nada que darle al otro, o hasta que lo que se le da al otro no le
/// cambia nada (no lo quiere: con los relojes desfasados, va más de un día por delante del suyo)
/// y no tiene más que dar (como mucho [`MAX_ROUNDS`]: lo que quede, en la siguiente).
pub async fn sync_with<F, Fut>(mem: &Arc<VoiceMemory>, mut exchange: F) -> SyncOutcome
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, String>>,
{
    let mut learned = false;
    let rounds = async {
        let mut theirs: Option<Digest> = None;
        let mut more = true;
        for _ in 0..MAX_ROUNDS {
            let t = theirs.clone();
            let req = blocking(mem, move |m| m.offer(t.as_ref())).await?;
            if theirs.is_some() && req.items.is_empty() && !more {
                break;
            }
            let reply = exchange(serde_json::to_value(&req).map_err(|e| e.to_string())?).await?;
            let reply: SyncReply = serde_json::from_value(reply)
                .map_err(|e| format!("respuesta no válida del otro equipo: {e}"))?;
            more = reply.more;
            let items = reply.items;
            if !items.is_empty() {
                learned |= blocking(mem, move |m| m.take(items).map(|(_, c)| c)).await?;
            }
            let stuck = !more && theirs.as_ref() == Some(&reply.have);
            theirs = Some(reply.have);
            if stuck {
                break;
            }
        }
        Ok::<(), String>(())
    };
    let error = rounds.await.err();
    SyncOutcome { learned, error }
}

/// Una operación de la memoria fuera del runtime (lee y escribe el fichero).
async fn blocking<T: Send + 'static>(
    mem: &Arc<VoiceMemory>,
    f: impl FnOnce(&VoiceMemory) -> Result<T, MemoryError> + Send + 'static,
) -> Result<T, String> {
    let m = mem.clone();
    tokio::task::spawn_blocking(move || f(&m))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Una memoria en `state` con un reloj que se pone a mano y los ids de las notas nuevas de
    /// uno en uno desde 1 (si está cogido, el siguiente).
    fn mem(state: &Path) -> (VoiceMemory, Arc<AtomicU64>) {
        mem_from(state, 1)
    }

    /// Como `mem`, con los ids desde `first`: dos equipos con `first` distintos no los repiten.
    fn mem_from(state: &Path, first: u64) -> (VoiceMemory, Arc<AtomicU64>) {
        let clock = Arc::new(AtomicU64::new(1000));
        let c = clock.clone();
        let next = AtomicU64::new(first);
        let m = VoiceMemory::with_clock(state.to_path_buf(), move || c.load(Ordering::SeqCst))
            .with_ids(move || next.fetch_add(1, Ordering::SeqCst));
        (m, clock)
    }

    fn set(clock: &AtomicU64, at: u64) {
        clock.store(at, Ordering::SeqCst);
    }

    /// Lo que hay en la carpeta de estado (sin temporales a medias).
    fn files(state: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(state)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn texts(s: &Snapshot) -> Vec<&str> {
        s.notes.iter().map(|n| n.text.as_str()).collect()
    }

    #[test]
    fn empty_without_file() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let (m, _) = mem(&state);
        assert_eq!(m.get().unwrap(), Snapshot::default());
        // Leer no crea nada.
        assert!(!state.exists());
    }

    #[test]
    fn notes_add_delete_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let (m, clock) = mem(&state);
        assert_eq!(m.add_note("la reunión es el jueves"), Ok(1));
        set(&clock, 2000);
        assert_eq!(m.add_note("el proyecto nuevo va en ~/obra"), Ok(2));
        let s = m.get().unwrap();
        assert_eq!(
            s.notes,
            vec![
                Note {
                    id: 1,
                    text: "la reunión es el jueves".into(),
                    at: 1000
                },
                Note {
                    id: 2,
                    text: "el proyecto nuevo va en ~/obra".into(),
                    at: 2000
                },
            ]
        );

        assert_eq!(m.delete_note(1), Ok(true));
        assert_eq!(m.delete_note(1), Ok(false));
        assert_eq!(m.delete_note(99), Ok(false));
        // El id de una borrada no se repite.
        assert_eq!(m.add_note("otra"), Ok(3));

        // Como tras reiniciar.
        let (again, _) = mem(&state);
        assert_eq!(
            texts(&again.get().unwrap()),
            vec!["el proyecto nuevo va en ~/obra", "otra"]
        );
        assert_eq!(again.add_note("y otra"), Ok(4));
        assert_eq!(m.get().unwrap().notes.len(), 3);
    }

    #[test]
    fn note_text_is_one_clean_line() {
        let dir = tempfile::tempdir().unwrap();
        let (m, _) = mem(dir.path());
        let id = m
            .add_note("  hola\r\nmundo\nya\tvale\u{1b}[201~\u{9b}x\u{7f}\u{85}fin  ")
            .unwrap();
        let s = m.get().unwrap();
        let n = s.notes.iter().find(|n| n.id == id).unwrap();
        assert_eq!(n.text, "hola mundo ya vale[201~x fin");

        for empty in ["", "   ", "\u{1b}\u{7}", " \n\r\t ", "\u{9b}\u{0}"] {
            assert_eq!(m.add_note(empty), Err(MemoryError::EmptyNote), "{empty:?}");
        }
        assert_eq!(MemoryError::EmptyNote.to_string(), "la nota está vacía");
        assert_eq!(m.get().unwrap().notes.len(), 1);
    }

    #[test]
    fn note_is_clipped_to_300_chars() {
        let dir = tempfile::tempdir().unwrap();
        let (m, _) = mem(dir.path());
        // Por caracteres, no por bytes.
        m.add_note(&"ñ".repeat(301)).unwrap();
        m.add_note(&"ñ".repeat(300)).unwrap();
        // Lo que queda al cortar, sin espacios al final.
        m.add_note(&format!("{} b", "a".repeat(299))).unwrap();
        let s = m.get().unwrap();
        assert_eq!(s.notes[0].text, "ñ".repeat(300));
        assert_eq!(s.notes[1].text, "ñ".repeat(300));
        assert_eq!(s.notes[2].text, "a".repeat(299));
    }

    #[test]
    fn at_most_50_notes() {
        let dir = tempfile::tempdir().unwrap();
        let (m, _) = mem(dir.path());
        for i in 0..MAX_NOTES {
            m.add_note(&format!("nota {i}")).unwrap();
        }
        assert_eq!(m.add_note("una más"), Err(MemoryError::Full));
        assert_eq!(MemoryError::Full.to_string(), "hay 50 notas: olvida alguna");
        assert_eq!(m.get().unwrap().notes.len(), MAX_NOTES);
        // Vacía sigue siendo vacía, aunque esté llena.
        assert_eq!(m.add_note(" "), Err(MemoryError::EmptyNote));

        assert_eq!(m.delete_note(10), Ok(true));
        assert_eq!(m.add_note("una más"), Ok(MAX_NOTES as u64 + 1));
        assert_eq!(m.add_note("y otra"), Err(MemoryError::Full));
    }

    #[test]
    fn call_id_is_checked() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let (m, _) = mem(&state);
        let long = "a".repeat(MAX_CALL_ID + 1);
        for bad in ["", long.as_str(), "a.b", "á", "a b", "a/b", "../x", "a\n"] {
            assert_eq!(
                m.put_call(bad, CallKind::Bitacora, "texto"),
                Err(MemoryError::BadCallId),
                "{bad:?}"
            );
        }
        assert!(!state.exists());
        assert_eq!(
            MemoryError::BadCallId.to_string(),
            "id de llamada no válido: de 1 a 64 caracteres entre A-Z, a-z, 0-9, '_' y '-'"
        );

        let max = "Z".repeat(MAX_CALL_ID);
        m.put_call(&max, CallKind::Resumen, "uno").unwrap();
        m.put_call("aZ09_-", CallKind::Resumen, "dos").unwrap();
        let ids: Vec<String> = m.get().unwrap().calls.into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![max, "aZ09_-".to_string()]);
    }

    #[test]
    fn call_text_keeps_lines_and_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let (m, clock) = mem(dir.path());
        m.put_call(
            "c1",
            CallKind::Bitacora,
            "  10:00 hola\r\n10:01 escribe\rya\u{1b}[201~\t\u{9b}\u{85}fin\n\n  ",
        )
        .unwrap();
        // El tabulador y U+0085, espacios; el resto de caracteres de control, fuera.
        assert_eq!(
            m.get().unwrap().calls[0].text,
            "10:00 hola\n10:01 escribe\nya[201~  fin"
        );
        assert_eq!(m.get().unwrap().calls[0].at, 1000);

        // Si pasa de 4000 caracteres, se queda el final (por caracteres, no por bytes).
        set(&clock, 2000);
        let head = "principio\n".repeat(50);
        let end = "ñ".repeat(MAX_CALL_TEXT - 4) + "\nfin";
        m.put_call("c2", CallKind::Bitacora, &format!("{head}{end}"))
            .unwrap();
        let c = m
            .get()
            .unwrap()
            .calls
            .into_iter()
            .find(|c| c.id == "c2")
            .unwrap();
        assert_eq!(c.text.chars().count(), MAX_CALL_TEXT);
        assert_eq!(c.text, end);
        // Si el corte cae a media línea, desde la siguiente.
        let line = "y".repeat(MAX_CALL_TEXT - 10);
        m.put_call(
            "c5",
            CallKind::Bitacora,
            &format!("{}\n   {line}", "x".repeat(100)),
        )
        .unwrap();
        let c = m
            .get()
            .unwrap()
            .calls
            .into_iter()
            .find(|c| c.id == "c5")
            .unwrap();
        assert_eq!(c.text, line);
        // Sin otra línea detrás, lo que quede de esa.
        m.put_call("c6", CallKind::Bitacora, &"z".repeat(MAX_CALL_TEXT + 7))
            .unwrap();
        let c = m
            .get()
            .unwrap()
            .calls
            .into_iter()
            .find(|c| c.id == "c6")
            .unwrap();
        assert_eq!(c.text, "z".repeat(MAX_CALL_TEXT));
        // Justo 4000, entero.
        let exact = "x".repeat(MAX_CALL_TEXT);
        m.put_call("c3", CallKind::Resumen, &exact).unwrap();
        let c = m
            .get()
            .unwrap()
            .calls
            .into_iter()
            .find(|c| c.id == "c3")
            .unwrap();
        assert_eq!(c.text, exact);

        for empty in ["", "  \n ", "\u{1b}\u{7}"] {
            assert_eq!(
                m.put_call("c4", CallKind::Resumen, empty),
                Err(MemoryError::EmptyText),
                "{empty:?}"
            );
        }
        assert_eq!(m.get().unwrap().calls.len(), 5);
    }

    #[test]
    fn a_log_does_not_replace_a_summary() {
        let dir = tempfile::tempdir().unwrap();
        let (m, clock) = mem(dir.path());
        m.put_call("c1", CallKind::Resumen, "el resumen").unwrap();
        let file = dir.path().join(FILE);
        let before = std::fs::read(&file).unwrap();

        // La bitácora que llega tarde (el guardado de cada 30 s) no lo pisa ni lo cambia de hora.
        set(&clock, 2000);
        assert_eq!(m.put_call("c1", CallKind::Bitacora, "la bitácora"), Ok(()));
        assert_eq!(
            m.get().unwrap().calls,
            vec![Call {
                id: "c1".into(),
                at: 1000,
                kind: CallKind::Resumen,
                text: "el resumen".into()
            }]
        );
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }

    #[test]
    fn a_summary_replaces_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let (m, clock) = mem(dir.path());
        m.put_call("c1", CallKind::Bitacora, "10:00 hola").unwrap();
        m.put_call("c2", CallKind::Bitacora, "otra llamada")
            .unwrap();
        // La bitácora se va guardando con el mismo id.
        set(&clock, 2000);
        m.put_call("c1", CallKind::Bitacora, "10:00 hola\n10:01 adiós")
            .unwrap();
        set(&clock, 3000);
        m.put_call("c1", CallKind::Resumen, "se habló de todo")
            .unwrap();
        let calls = m.get().unwrap().calls;
        assert_eq!(calls.len(), 2);
        let c1 = calls.iter().find(|c| c.id == "c1").unwrap();
        assert_eq!(
            *c1,
            Call {
                id: "c1".into(),
                at: 3000,
                kind: CallKind::Resumen,
                text: "se habló de todo".into()
            }
        );
        // Un resumen sí sustituye a otro.
        set(&clock, 4000);
        m.put_call("c1", CallKind::Resumen, "mejor resumen")
            .unwrap();
        let calls = m.get().unwrap().calls;
        assert_eq!(calls.len(), 2);
        let c1 = calls.iter().find(|c| c.id == "c1").unwrap();
        assert_eq!((c1.at, c1.text.as_str()), (4000, "mejor resumen"));
        let c2 = calls.iter().find(|c| c.id == "c2").unwrap();
        assert_eq!((c2.at, c2.kind), (1000, CallKind::Bitacora));
    }

    #[test]
    fn at_most_20_calls_dropping_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let (m, clock) = mem(dir.path());
        for i in 0..MAX_CALLS as u64 {
            set(&clock, 1000 + i);
            m.put_call(&format!("c{i}"), CallKind::Resumen, "r")
                .unwrap();
        }
        // Sustituir una que ya está no tira ninguna (y la pone al día).
        set(&clock, 2000);
        m.put_call("c0", CallKind::Resumen, "r2").unwrap();
        let calls = m.get().unwrap().calls;
        assert_eq!(calls.len(), MAX_CALLS);
        assert!(calls.iter().any(|c| c.id == "c0" && c.at == 2000));

        // La 21: se va la más vieja por la hora (c1), no la primera que entró (c0).
        set(&clock, 3000);
        m.put_call("nueva", CallKind::Bitacora, "b").unwrap();
        let calls = m.get().unwrap().calls;
        assert_eq!(calls.len(), MAX_CALLS);
        assert!(!calls.iter().any(|c| c.id == "c1"));
        assert!(calls.iter().any(|c| c.id == "c0"));
        assert!(calls.iter().any(|c| c.id == "nueva"));

        // Aunque el reloj vaya hacia atrás, la que se acaba de guardar se queda.
        set(&clock, 1);
        m.put_call("atrasada", CallKind::Resumen, "r").unwrap();
        let calls = m.get().unwrap().calls;
        assert_eq!(calls.len(), MAX_CALLS);
        assert!(calls.iter().any(|c| c.id == "atrasada"));
        assert!(!calls.iter().any(|c| c.id == "c2"));
    }

    #[test]
    fn a_broken_file_is_an_empty_memory() {
        for broken in [
            "{ esto no es memoria",
            "",
            "{\"notes\": 5}",
            "[1]",
            "\u{0}\u{1}",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(FILE);
            std::fs::write(&file, broken).unwrap();
            let (m, _) = mem(dir.path());
            assert_eq!(m.get().unwrap(), Snapshot::default(), "{broken:?}");
            // Apartado, tal cual, para mirarlo.
            let bad = dir.path().join(format!("{FILE}.bad"));
            assert_eq!(std::fs::read_to_string(&bad).unwrap(), broken);
            assert!(!file.exists());
            // El primer cambio lo reescribe, entero y bien.
            assert_eq!(m.add_note("nueva"), Ok(1));
            let data: Data = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(data.notes.len(), 1);
            let (again, _) = mem(dir.path());
            assert_eq!(texts(&again.get().unwrap()), vec!["nueva"]);
        }
    }

    /// Si ya hay un `.bad` (de otra vez), no se pisa: el nuevo va con la hora.
    #[test]
    fn an_older_bad_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let bad = dir.path().join(format!("{FILE}.bad"));
        std::fs::write(&bad, "el de antes").unwrap();
        std::fs::write(&file, "{ roto").unwrap();
        let (m, _) = mem(dir.path());
        assert_eq!(m.get().unwrap(), Snapshot::default());
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "el de antes");
        let stamped = dir.path().join(format!("{FILE}.bad.1000"));
        assert_eq!(std::fs::read_to_string(&stamped).unwrap(), "{ roto");
        assert!(!file.exists());
        assert_eq!(m.add_note("nueva"), Ok(1));
    }

    /// Uno que no se entiende y no se puede apartar es un error (500 en la API), no una memoria
    /// vacía: si no, el primer cambio lo pisaría sin que nadie lo hubiera mirado.
    #[test]
    fn a_broken_file_that_cannot_be_set_aside_is_an_error() {
        for stamped_is_dir in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(FILE);
            let bad = dir.path().join(format!("{FILE}.bad"));
            let stamped = dir.path().join(format!("{FILE}.bad.1000"));
            std::fs::write(&file, "{ roto").unwrap();
            std::fs::write(&bad, "el de antes").unwrap();
            // Donde iría ya hay algo (una carpeta, o un fichero que no se pisa).
            if stamped_is_dir {
                std::fs::create_dir(&stamped).unwrap();
            } else {
                std::fs::write(&stamped, "el otro").unwrap();
            }
            let (m, _) = mem(dir.path());
            for e in [
                m.get().unwrap_err(),
                m.add_note("una").unwrap_err(),
                m.delete_note(1).unwrap_err(),
                m.put_call("c1", CallKind::Resumen, "r").unwrap_err(),
            ] {
                assert!(matches!(e, MemoryError::Read(_)), "{e:?}");
                let en = crate::i18n::english(&e.to_string());
                assert!(
                    en.starts_with("could not read the memory: it can't be understood ("),
                    "{en}"
                );
                assert!(
                    en.contains(") and could not be set aside as voice-memory.json.bad.1000: "),
                    "{en}"
                );
            }
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ roto");
            assert_eq!(std::fs::read_to_string(&bad).unwrap(), "el de antes");
            if stamped_is_dir {
                assert_eq!(std::fs::read_dir(&stamped).unwrap().count(), 0);
            } else {
                assert_eq!(std::fs::read_to_string(&stamped).unwrap(), "el otro");
            }
        }
    }

    /// Con ids repetidos (un fichero tocado a mano): de cada nota, la última; de cada llamada, el
    /// resumen antes que la bitácora y, si no, la más nueva (como al juntar con otro equipo). Se
    /// mira después de limpiar, y antes de los límites.
    #[test]
    fn repeated_ids_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let raw = serde_json::json!({
            "version": VERSION,
            "notes": [
                {"id": 1, "text": "uno", "at": 1},
                {"id": 2, "text": "dos", "at": 2},
                {"id": 1, "text": "uno bis", "at": 3},
                {"id": 3, "text": " ", "at": 4},
                {"id": 3, "text": "tres", "at": 5},
                {"id": 2, "text": "\u{7}", "at": 6},
            ],
            "calls": [
                {"id": "c1", "at": 5, "kind": "resumen", "text": "nueva"},
                {"id": "c1", "at": 3, "kind": "resumen", "text": "vieja"},
                {"id": "c2", "at": 4, "kind": "resumen", "text": "a"},
                {"id": "c2", "at": 4, "kind": "bitacora", "text": "b"},
                {"id": "c3", "at": 1, "kind": "resumen", "text": "x"},
                {"id": "c3", "at": 9, "kind": "resumen", "text": ""},
            ],
        });
        std::fs::write(&file, raw.to_string()).unwrap();
        let (m, _) = mem(dir.path());
        let s = m.get().unwrap();
        let notes: Vec<(u64, &str)> = s.notes.iter().map(|n| (n.id, n.text.as_str())).collect();
        assert_eq!(notes, vec![(2, "dos"), (1, "uno bis"), (3, "tres")]);
        let calls: Vec<(&str, u64, &str)> = s
            .calls
            .iter()
            .map(|c| (c.id.as_str(), c.at, c.text.as_str()))
            .collect();
        assert_eq!(
            calls,
            vec![("c3", 1, "x"), ("c2", 4, "a"), ("c1", 5, "nueva")]
        );

        // Los repetidos no se comen el sitio de los demás.
        let notes: Vec<serde_json::Value> = (0..2 * MAX_NOTES)
            .map(|i| serde_json::json!({"id": i % MAX_NOTES + 1, "text": format!("n{i}"), "at": i}))
            .collect();
        let calls: Vec<serde_json::Value> = (0..2 * MAX_CALLS)
            .map(|i| serde_json::json!({"id": format!("c{}", i % MAX_CALLS), "at": i, "kind": "resumen", "text": "r"}))
            .collect();
        std::fs::write(
            &file,
            serde_json::json!({"version": VERSION, "notes": notes, "calls": calls}).to_string(),
        )
        .unwrap();
        let s = m.get().unwrap();
        assert_eq!(s.notes.len(), MAX_NOTES);
        assert!(
            s.notes
                .iter()
                .all(|n| n.text == format!("n{}", n.id - 1 + MAX_NOTES as u64))
        );
        assert_eq!(s.calls.len(), MAX_CALLS);
        assert!(s.calls.iter().all(|c| c.at >= MAX_CALLS as u64));
    }

    #[test]
    fn a_partial_file_keeps_what_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        // Sin llamadas ni lápidas: lo que hay.
        std::fs::write(
            &file,
            r#"{"version": 2, "notes": [{"id": 7, "text": "siete", "at": 1}]}"#,
        )
        .unwrap();
        let (m, _) = mem(dir.path());
        assert_eq!(texts(&m.get().unwrap()), vec!["siete"]);
        assert_eq!(m.get().unwrap().notes[0].id, 7);
        assert_eq!(m.get().unwrap().calls, vec![]);
        assert_eq!(m.add_note("ocho"), Ok(1));
    }

    /// La memoria de un nido de antes (ids de contador, `next_note`, sin versión ni lápidas) se
    /// sigue leyendo entera. Sus ids, que en otro equipo pueden ser los mismos con otras notas,
    /// pasan a unos que no chocan: salen del texto y la hora, así que son los mismos cada vez que
    /// se lee (leer no escribe) y en cualquier equipo que tuviera la misma nota.
    #[test]
    fn an_old_memory_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let old = r#"{
            "notes": [{"id": 1, "text": "uno", "at": 5}, {"id": 2, "text": "dos", "at": 6}],
            "calls": [{"id": "c1", "at": 7, "kind": "bitácora", "text": "hola"}],
            "next_note": 3
        }"#;
        std::fs::write(&file, old).unwrap();
        let (m, _) = mem(dir.path());
        let s = m.get().unwrap();
        assert_eq!(texts(&s), vec!["uno", "dos"]);
        assert_eq!(s.notes.iter().map(|n| n.at).collect::<Vec<_>>(), vec![5, 6]);
        assert_eq!(
            s.calls,
            vec![Call {
                id: "c1".into(),
                at: 7,
                kind: CallKind::Bitacora,
                text: "hola".into()
            }]
        );
        let ids: Vec<u64> = s.notes.iter().map(|n| n.id).collect();
        assert!(
            ids.iter()
                .all(|&id| (1..NOTE_ID_SPACE).contains(&id) && id > 2),
            "{ids:?}"
        );
        assert_ne!(ids[0], ids[1]);
        assert_eq!(m.get().unwrap(), s);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), old);

        // Con esos ids se borra, y lo que se escribe ya es de ahora, con los mismos ids.
        assert_eq!(m.delete_note(ids[0]), Ok(true));
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(raw["version"], VERSION);
        assert_eq!(raw["notes"][0]["id"], ids[1]);
        assert_eq!(raw["forgotten"][0]["id"], ids[0]);
        assert_eq!(texts(&m.get().unwrap()), vec!["dos"]);
    }

    /// Los ids de las notas no pasan de 2^53 − 1 (la web los guarda exactos), ni con un fichero
    /// tocado a mano.
    #[test]
    fn note_ids_stay_exact_for_the_web() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let (big, max) = (MAX_NOTE_ID + 1, u64::MAX);
        std::fs::write(
            &file,
            format!(
                r#"{{"version": 2, "notes": [{{"id": {big}, "text": "x", "at": 1}},
                {{"id": {max}, "text": "y", "at": 1}}, {{"id": {MAX_NOTE_ID}, "text": "z", "at": 1}}],
                "forgotten": [{{"id": {big}, "at": 1}}]}}"#
            ),
        )
        .unwrap();
        let (m, _) = mem(dir.path());
        assert_eq!(texts(&m.get().unwrap()), vec!["z"]);
    }

    /// Los ids de las notas nuevas son al azar, de hasta nueve cifras: dos equipos que apuntan a
    /// la vez no los repiten. Nunca el de una nota que hay ni el de una borrada (su lápida).
    #[test]
    fn new_note_ids_do_not_repeat() {
        let dir = tempfile::tempdir().unwrap();
        // Se sacan del final.
        let next = Arc::new(std::sync::Mutex::new(vec![9, 5, 0, NOTE_ID_SPACE, 5, 3]));
        let n = next.clone();
        let m = VoiceMemory::with_clock(dir.path().to_path_buf(), || 1000)
            .with_ids(move || n.lock().unwrap().pop().unwrap_or(0));
        assert_eq!(m.add_note("tres"), Ok(3));
        assert_eq!(m.add_note("cinco"), Ok(5));
        // Ni el 5, que está, ni uno de diez cifras, ni 0.
        assert_eq!(m.add_note("nueve"), Ok(9));
        assert_eq!(m.delete_note(9), Ok(true));
        *next.lock().unwrap() = vec![4, 9, 3];
        assert_eq!(m.add_note("cuatro"), Ok(4));
        // Si no sale ninguno libre, no se apunta.
        next.lock().unwrap().clear();
        assert_eq!(m.add_note("otra"), Err(MemoryError::Full));

        // Los de verdad.
        let dir = tempfile::tempdir().unwrap();
        let m = VoiceMemory::new(dir.path().to_path_buf());
        let ids: HashSet<u64> = (0..MAX_NOTES)
            .map(|i| m.add_note(&format!("n{i}")).unwrap())
            .collect();
        assert_eq!(ids.len(), MAX_NOTES);
        assert!(ids.iter().all(|id| (1..NOTE_ID_SPACE).contains(id)));
    }

    /// Un fichero tocado a mano pasa por lo mismo que lo que llega por la API.
    #[test]
    fn what_is_read_is_cleaned_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        let mut notes: Vec<serde_json::Value> = (1..=110u64)
            .map(|i| serde_json::json!({"id": i, "text": format!("nota {i}"), "at": i}))
            .collect();
        notes[109]["text"] = format!("a\u{1b}[2J\nb{}", "c".repeat(400)).into();
        notes.push(serde_json::json!({"id": 111, "text": " \u{7} ", "at": 111}));
        let mut calls: Vec<serde_json::Value> = (1..=25u64)
            .map(|i| serde_json::json!({"id": format!("c{i}"), "at": i, "kind": "resumen", "text": "r"}))
            .collect();
        calls[24]["text"] = format!("{}\u{9b}fin", "x".repeat(5000)).into();
        calls.push(serde_json::json!({"id": "../mal", "at": 99, "kind": "bitacora", "text": "b"}));
        calls
            .push(serde_json::json!({"id": "vacía", "at": 99, "kind": "resumen", "text": "\u{0}"}));
        // Con algo que ya no se guarda (el handle para retomar, ahora en el hub): se ignora.
        let raw = serde_json::json!({
            "version": VERSION, "notes": notes, "calls": calls,
            "resume": {"handle": "h", "at": 1},
        });
        std::fs::write(&file, raw.to_string()).unwrap();
        let (m, _) = mem(dir.path());
        let s = m.get().unwrap();
        // Las 100 últimas, limpias y recortadas.
        assert_eq!(s.notes.len(), MAX_JOINED_NOTES);
        assert_eq!(s.notes[0].id, 11);
        let last = &s.notes[MAX_JOINED_NOTES - 1];
        assert_eq!(last.id, 110);
        assert_eq!(last.text, format!("a[2J b{}", "c".repeat(MAX_NOTE - 6)));
        // Las 20 más nuevas, con su texto recortado por el final.
        assert_eq!(s.calls.len(), MAX_CALLS);
        assert_eq!(s.calls[0].id, "c6");
        let newest = &s.calls[MAX_CALLS - 1];
        assert_eq!(newest.id, "c25");
        assert_eq!(newest.text.chars().count(), MAX_CALL_TEXT);
        assert!(newest.text.ends_with("xfin"));
        assert!(serde_json::to_value(&s).unwrap().get("resume").is_none());
        // Y el primer cambio lo reescribe sin ello.
        m.delete_note(11).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert!(raw.get("resume").is_none(), "{raw}");
    }

    #[test]
    fn the_unaccented_kind_is_accepted_too() {
        let kind: CallKind = serde_json::from_str("\"bitacora\"").unwrap();
        assert_eq!(kind, CallKind::Bitacora);
        assert_eq!(serde_json::to_string(&kind).unwrap(), "\"bitácora\"");
    }

    #[test]
    fn a_failed_save_keeps_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let (m, _) = mem(dir.path());
        m.add_note("una").unwrap();
        let before = std::fs::read(dir.path().join(FILE)).unwrap();
        // El temporal no se puede crear: el cambio falla y el fichero bueno sigue intacto.
        std::fs::create_dir(dir.path().join(format!("{FILE}.tmp"))).unwrap();
        let e = m.add_note("dos").unwrap_err();
        assert!(matches!(e, MemoryError::Save(_)), "{e:?}");
        assert_eq!(std::fs::read(dir.path().join(FILE)).unwrap(), before);
        assert_eq!(texts(&m.get().unwrap()), vec!["una"]);
    }

    #[test]
    fn deleting_the_file_forgets_everything() {
        let dir = tempfile::tempdir().unwrap();
        let (m, _) = mem(dir.path());
        m.add_note("una").unwrap();
        m.put_call("c1", CallKind::Resumen, "r").unwrap();
        std::fs::remove_file(dir.path().join(FILE)).unwrap();
        assert_eq!(m.get().unwrap(), Snapshot::default());
        assert_eq!(m.add_note("otra"), Ok(2));
        assert_eq!(texts(&m.get().unwrap()), vec!["otra"]);
    }

    #[test]
    fn json_shape() {
        let dir = tempfile::tempdir().unwrap();
        let (m, _) = mem(dir.path());
        assert_eq!(
            serde_json::to_value(m.get().unwrap()).unwrap(),
            serde_json::json!({"notes": [], "calls": []})
        );
        m.add_note("n").unwrap();
        m.put_call("c1", CallKind::Bitacora, "b").unwrap();
        m.put_call("c2", CallKind::Resumen, "r").unwrap();
        assert_eq!(
            serde_json::to_value(m.get().unwrap()).unwrap(),
            serde_json::json!({
                "notes": [{"id": 1, "text": "n", "at": 1000}],
                "calls": [
                    {"id": "c1", "at": 1000, "kind": "bitácora", "text": "b"},
                    {"id": "c2", "at": 1000, "kind": "resumen", "text": "r"},
                ],
            })
        );
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join(FILE)).unwrap()).unwrap();
        assert_eq!(raw["version"], VERSION);
        assert!(raw.get("next_note").is_none(), "{raw}");
        assert_eq!(raw["forgotten"], serde_json::json!([]));
        assert_eq!(raw["calls"][0]["kind"], "bitácora");
    }

    #[test]
    fn writes_leave_only_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let (m, _) = mem(&state);
        let only = vec![FILE.to_string()];
        m.add_note("una").unwrap();
        assert_eq!(files(&state), only);
        m.delete_note(1).unwrap();
        assert_eq!(files(&state), only);
        m.put_call("c1", CallKind::Bitacora, "b").unwrap();
        assert_eq!(files(&state), only);
        m.put_call("c1", CallKind::Resumen, "r").unwrap();
        assert_eq!(files(&state), only);
        let _ = m.add_note("");
        let _ = m.put_call("x.y", CallKind::Resumen, "r");
        assert_eq!(files(&state), only);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(state.join(FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let (m, _) = mem(&state);
        // La carpeta de estado es un fichero: no se puede escribir dentro.
        std::fs::write(&state, "no soy una carpeta").unwrap();
        assert_eq!(m.get().unwrap(), Snapshot::default());
        for e in [
            m.add_note("una").unwrap_err(),
            m.put_call("c1", CallKind::Resumen, "r").unwrap_err(),
        ] {
            assert!(matches!(e, MemoryError::Save(_)), "{e:?}");
            assert!(
                e.to_string().starts_with("no se pudo guardar la memoria: "),
                "{e}"
            );
        }
        // Lo que no cambia nada no escribe (ni falla).
        assert_eq!(m.delete_note(1), Ok(false));
        assert_eq!(
            std::fs::read_to_string(&state).unwrap(),
            "no soy una carpeta"
        );
    }

    #[test]
    fn an_unreadable_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        // El fichero es una carpeta: leerlo falla (no es que falte ni que esté roto).
        std::fs::create_dir(dir.path().join(FILE)).unwrap();
        let (m, _) = mem(dir.path());
        let e = m.get().unwrap_err();
        assert!(matches!(e, MemoryError::Read(_)), "{e:?}");
        let e = m.add_note("una").unwrap_err();
        assert!(matches!(e, MemoryError::Read(_)), "{e:?}");
        assert!(
            e.to_string().starts_with("no se pudo leer la memoria: "),
            "{e}"
        );
        assert!(dir.path().join(FILE).is_dir());
    }

    /// Lo que devuelve la API sale en inglés si la petición no prefiere español.
    #[test]
    fn errors_are_translated() {
        for e in [
            MemoryError::EmptyNote,
            MemoryError::Full,
            MemoryError::EmptyText,
            MemoryError::BadCallId,
            MemoryError::Read("e".into()),
            MemoryError::Save("e".into()),
        ] {
            let es = e.to_string();
            assert_ne!(crate::i18n::english(&es), es, "sin traducir: {es}");
        }
    }

    // ---------- La copia entre equipos ----------

    /// Lo que cabe en un mensaje del canal entre nidos: la petición va en el primer mensaje de
    /// `MODE_PEER` y la respuesta, envuelta en `{"ok": …}`, en el segundo (`PEER_ROOM`).
    fn fits_in_a_message(json: &str) {
        assert!(
            json.len() + 64 <= crate::e2e::PEER_ROOM,
            "{} bytes no caben",
            json.len()
        );
    }

    /// Cómo se llega a `to` desde otro equipo, como lo hace el canal entre nidos (`MODE_PEER`):
    /// lo que va y lo que vuelve, en JSON y midiendo que quepa. Cuenta las vueltas en `rounds`.
    fn link(
        to: Arc<VoiceMemory>,
        rounds: Arc<AtomicU64>,
    ) -> impl FnMut(
        serde_json::Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send>,
    > {
        move |params| {
            let to = to.clone();
            rounds.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let req = serde_json::json!({"method": SYNC_METHOD, "params": params, "at": 1});
                fits_in_a_message(&req.to_string());
                let req: SyncRequest =
                    serde_json::from_value(req["params"].clone()).map_err(|e| e.to_string())?;
                let reply = to.answer(req).map_err(|e| e.to_string())?;
                let reply = serde_json::to_value(reply).unwrap();
                fits_in_a_message(&serde_json::json!({ "ok": reply }).to_string());
                Ok(reply)
            })
        }
    }

    /// Junta `a` con `b` (pide `a`): si `a` se enteró de algo.
    async fn sync(a: &Arc<VoiceMemory>, b: &Arc<VoiceMemory>) -> bool {
        let out = sync_with(a, link(b.clone(), Arc::new(AtomicU64::new(0)))).await;
        assert_eq!(out.error, None);
        out.learned
    }

    /// Dos equipos, cada uno con su memoria (y sus ids, que no se repiten) y su reloj.
    fn two(dir: &Path) -> [(Arc<VoiceMemory>, Arc<AtomicU64>); 2] {
        [1, 1001].map(|first| {
            let (m, clock) = mem_from(&dir.join(first.to_string()), first);
            (Arc::new(m), clock)
        })
    }

    #[tokio::test]
    async fn notes_are_copied_and_deletions_too() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, ca), (b, cb)] = two(dir.path());
        let uno = a.add_note("uno").unwrap();
        assert!(sync(&b, &a).await);
        assert_eq!(texts(&b.get().unwrap()), vec!["uno"]);
        assert_eq!(b.get().unwrap().notes[0].id, uno);

        // Uno la borra y el otro apunta otra: al juntar, en los dos, la nueva y sin la borrada.
        set(&cb, 2000);
        assert_eq!(b.delete_note(uno), Ok(true));
        set(&ca, 3000);
        let dos = a.add_note("dos").unwrap();
        assert!(sync(&a, &b).await);
        assert_eq!(a.get().unwrap(), b.get().unwrap());
        assert_eq!(texts(&a.get().unwrap()), vec!["dos"]);
        assert_eq!(a.get().unwrap().notes[0].id, dos);

        // Ya están iguales: nada que juntar, y no se escribe.
        let files = [a.path.clone(), b.path.clone()].map(|p| std::fs::read(p).unwrap());
        assert!(!sync(&a, &b).await);
        assert!(!sync(&b, &a).await);
        assert_eq!(
            [a.path.clone(), b.path.clone()].map(|p| std::fs::read(p).unwrap()),
            files
        );

        // La lápida no deja volver la nota de un equipo que aún no se había enterado.
        let dir2 = tempfile::tempdir().unwrap();
        let (c, _) = mem_from(dir2.path(), 5001);
        let c = Arc::new(c);
        let stale = serde_json::json!({
            "version": VERSION,
            "notes": [{"id": uno, "text": "uno", "at": 1000}],
        });
        std::fs::write(&c.path, stale.to_string()).unwrap();
        sync(&c, &a).await;
        assert_eq!(texts(&c.get().unwrap()), vec!["dos"]);
        assert_eq!(texts(&a.get().unwrap()), vec!["dos"]);
    }

    /// Dos equipos con la memoria de un nido de antes y la misma nota 1 con textos distintos: al
    /// juntar, las dos notas en los dos, con los mismos ids; borrar una no borra la otra. La
    /// misma nota en los dos (mismo texto y hora) queda una.
    #[tokio::test]
    async fn old_memories_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, _), (b, _)] = two(dir.path());
        for (m, text) in [(&a, "en A"), (&b, "en B")] {
            let old = serde_json::json!({
                "notes": [
                    {"id": 1, "text": text, "at": if text == "en A" { 10 } else { 11 }},
                    {"id": if text == "en A" { 2 } else { 7 }, "text": "compartida", "at": 20},
                ],
                "next_note": 8,
            });
            std::fs::create_dir_all(m.path.parent().unwrap()).unwrap();
            std::fs::write(&m.path, old.to_string()).unwrap();
        }
        sync(&a, &b).await;
        let s = a.get().unwrap();
        assert_eq!(s, b.get().unwrap());
        assert_eq!(texts(&s), vec!["en A", "en B", "compartida"]);
        let en_a = s.notes[0].id;
        assert_eq!(a.delete_note(en_a), Ok(true));
        sync(&b, &a).await;
        assert_eq!(texts(&b.get().unwrap()), vec!["en B", "compartida"]);
        assert_eq!(a.get().unwrap(), b.get().unwrap());
    }

    /// Las llamadas, por su id y sin repetirse: el resumen gana a la bitácora aunque sea de
    /// antes; entre dos del mismo tipo, la más nueva.
    #[tokio::test]
    async fn calls_are_joined_without_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, ca), (b, cb)] = two(dir.path());
        set(&cb, 900);
        b.put_call("c1", CallKind::Resumen, "el resumen").unwrap();
        b.put_call("c3", CallKind::Resumen, "viejo").unwrap();
        set(&ca, 1000);
        a.put_call("c1", CallKind::Bitacora, "la bitácora tardía")
            .unwrap();
        a.put_call("c2", CallKind::Bitacora, "otra").unwrap();
        a.put_call("c3", CallKind::Resumen, "nuevo").unwrap();
        assert!(sync(&a, &b).await);
        let s = a.get().unwrap();
        assert_eq!(s, b.get().unwrap());
        let calls: Vec<(&str, CallKind, &str)> = s
            .calls
            .iter()
            .map(|c| (c.id.as_str(), c.kind, c.text.as_str()))
            .collect();
        assert_eq!(
            calls,
            vec![
                ("c1", CallKind::Resumen, "el resumen"),
                ("c2", CallKind::Bitacora, "otra"),
                ("c3", CallKind::Resumen, "nuevo"),
            ]
        );
    }

    /// Lo que se sustituye aquí gana al juntar, aunque el reloj haya ido hacia atrás.
    #[tokio::test]
    async fn a_replaced_call_wins_even_if_the_clock_went_back() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, ca), (b, cb)] = two(dir.path());
        set(&ca, 5000);
        a.put_call("c1", CallKind::Resumen, "primero").unwrap();
        sync(&b, &a).await;
        set(&ca, 1000);
        a.put_call("c1", CallKind::Resumen, "mejor").unwrap();
        assert_eq!(a.get().unwrap().calls[0].at, 5001);
        set(&cb, 6000);
        sync(&b, &a).await;
        assert_eq!(b.get().unwrap().calls[0].text, "mejor");
        assert_eq!(a.get().unwrap(), b.get().unwrap());
    }

    /// Juntas, los límites: las 100 notas y las 20 llamadas más nuevas.
    #[tokio::test]
    async fn joined_memories_keep_the_limits() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, ca), (b, cb)] = two(dir.path());
        for i in 0..30u64 {
            set(&ca, 1000 + i);
            a.add_note(&format!("a{i}")).unwrap();
            a.put_call(&format!("a{i}"), CallKind::Resumen, "r")
                .unwrap();
            set(&cb, 2000 + i);
            b.add_note(&format!("b{i}")).unwrap();
            b.put_call(&format!("b{i}"), CallKind::Resumen, "r")
                .unwrap();
        }
        sync(&a, &b).await;
        let s = a.get().unwrap();
        assert_eq!(s, b.get().unwrap());
        // Las notas, todas (hasta 100).
        assert_eq!(s.notes.len(), 60);
        assert_eq!(s.notes[0].text, "a0");
        assert_eq!(s.notes[59].text, "b29");
        assert_eq!(s.calls.len(), MAX_CALLS);
        assert!(s.calls.iter().all(|c| c.id.starts_with('b')));
        // Y no se queda reenviando lo que el otro tira.
        let rounds = Arc::new(AtomicU64::new(0));
        let out = sync_with(&a, link(b.clone(), rounds.clone())).await;
        assert_eq!(out, SyncOutcome::default());
        assert_eq!(rounds.load(Ordering::SeqCst), 1);
    }

    /// Una memoria llena, con los textos más largos (y lo que más ocupa en JSON), no cabe en un
    /// mensaje: va en varias vueltas, cada una dentro de su mensaje.
    #[tokio::test]
    async fn a_full_memory_goes_in_several_rounds() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, ca), (b, _)] = two(dir.path());
        for i in 0..MAX_NOTES as u64 {
            set(&ca, 1000 + i);
            a.add_note(&format!("{i} {}", "ñ\"".repeat(MAX_NOTE)))
                .unwrap();
        }
        for i in 0..MAX_CALLS as u64 {
            set(&ca, 2000 + i);
            let text = format!("{i}\n{}", "ñ\\\"€".repeat(MAX_CALL_TEXT));
            a.put_call(&format!("llamada-{i}"), CallKind::Resumen, &text)
                .unwrap();
        }
        let rounds = Arc::new(AtomicU64::new(0));
        let out = sync_with(&b, link(a.clone(), rounds.clone())).await;
        assert_eq!((out.learned, out.error), (true, None));
        assert!(rounds.load(Ordering::SeqCst) > 2);
        assert_eq!(a.get().unwrap(), b.get().unwrap());
        // Y al revés: quien pide también manda en varias vueltas.
        let dir2 = tempfile::tempdir().unwrap();
        let (c, _) = mem_from(dir2.path(), 9001);
        let c = Arc::new(c);
        sync(&a, &c).await;
        assert_eq!(a.get().unwrap(), c.get().unwrap());
    }

    /// Tres equipos que se juntan de dos en dos, en cualquier orden, acaban con la misma memoria.
    #[tokio::test]
    async fn three_memories_end_up_the_same_in_any_order() {
        type Pair = (usize, usize);
        let orders: [&[Pair]; 3] = [
            &[(0, 1), (1, 2), (2, 0), (0, 1)],
            &[(2, 1), (0, 2), (1, 0), (2, 1)],
            &[(1, 2), (1, 0), (2, 0), (1, 2)],
        ];
        let mut results = vec![];
        for order in orders {
            let dir = tempfile::tempdir().unwrap();
            let ms: Vec<(Arc<VoiceMemory>, Arc<AtomicU64>)> = [1, 1001, 2001]
                .into_iter()
                .map(|first| {
                    let (m, c) = mem_from(&dir.path().join(first.to_string()), first);
                    (Arc::new(m), c)
                })
                .collect();
            for (i, (m, c)) in ms.iter().enumerate() {
                let i = i as u64;
                set(c, 1000 + i);
                m.add_note(&format!("nota {i}")).unwrap();
                m.put_call("misma", CallKind::Bitacora, &format!("bitácora {i}"))
                    .unwrap();
                m.put_call(&format!("c{i}"), CallKind::Resumen, "r")
                    .unwrap();
            }
            // El segundo hace el resumen de «misma» y el tercero borra la nota del primero.
            set(&ms[1].1, 500);
            ms[1]
                .0
                .put_call("misma", CallKind::Resumen, "el resumen")
                .unwrap();
            sync(&ms[2].0, &ms[0].0).await;
            set(&ms[2].1, 3000);
            assert_eq!(ms[2].0.delete_note(1), Ok(true));
            for &(x, y) in order {
                sync(&ms[x].0, &ms[y].0).await;
            }
            let s = ms[0].0.get().unwrap();
            assert_eq!(s, ms[1].0.get().unwrap());
            assert_eq!(s, ms[2].0.get().unwrap());
            results.push(s);
        }
        assert_eq!(results[0], results[1]);
        assert_eq!(results[0], results[2]);
        assert_eq!(texts(&results[0]), vec!["nota 1", "nota 2"]);
        let misma = results[0].calls.iter().find(|c| c.id == "misma").unwrap();
        assert_eq!(misma.text, "el resumen");
    }

    /// Lo que llega pasa por las mismas limpiezas y límites, y lo de más de un día por delante
    /// de nuestro reloj (que ganaría siempre) no entra.
    #[test]
    fn what_comes_in_is_cleaned() {
        let dir = tempfile::tempdir().unwrap();
        let (m, clock) = mem(dir.path());
        set(&clock, 40 * DAY_MS);
        let far = 42 * DAY_MS;
        let req: SyncRequest = serde_json::from_value(serde_json::json!({
            "have": {},
            "items": {
                "notes": [
                    {"id": 1, "text": "a\u{1b}\nb", "at": 5},
                    {"id": 2, "text": "del futuro", "at": far},
                    {"id": 3, "text": " ", "at": 5},
                    {"id": MAX_NOTE_ID + 1, "text": "grande", "at": 5},
                ],
                "forgotten": [{"id": 4, "at": far}, {"id": 5, "at": 6}],
                "calls": [
                    {"id": "c1", "at": 5, "kind": "resumen", "text": "x".repeat(MAX_CALL_TEXT + 5)},
                    {"id": "c2", "at": far, "kind": "resumen", "text": "futuro"},
                    {"id": "../c3", "at": 5, "kind": "resumen", "text": "mal id"},
                ],
            },
        }))
        .unwrap();
        let reply = m.answer(req).unwrap();
        let s = m.get().unwrap();
        assert_eq!(texts(&s), vec!["a b"]);
        assert_eq!(s.calls.len(), 1);
        assert_eq!(s.calls[0].text.chars().count(), MAX_CALL_TEXT);
        // La lápida vieja (más de 30 días) no entra; la del futuro, tampoco.
        assert!(reply.have.forgotten.is_empty(), "{:?}", reply.have);
        // Lo que contesta es lo que tiene ahora.
        assert_eq!(
            reply.have.notes,
            vec![Stamp {
                id: 1,
                at: 5,
                h: text_hash("a b")
            }]
        );
        assert!(!reply.more);
        // Y, como quien pidió no tiene nada, se lo da.
        assert_eq!(
            reply.items.notes.iter().map(|n| n.id).collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(reply.items.calls.len(), 1);
        assert!(reply.items.forgotten.is_empty());
    }

    /// Un nido de antes (que no conoce la copia, o no contesta) o una respuesta que no se
    /// entiende no tocan nada.
    #[tokio::test]
    async fn an_old_nido_breaks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _) = mem(dir.path());
        let a = Arc::new(a);
        a.add_note("una").unwrap();
        a.put_call("c1", CallKind::Resumen, "r").unwrap();
        let before = std::fs::read(&a.path).unwrap();
        let old = |_: serde_json::Value| async {
            Err::<serde_json::Value, String>(
                "«voice_memory» no se puede pedir desde otro equipo".into(),
            )
        };
        assert!(sync_with(&a, old).await.error.is_some());
        for weird in [
            serde_json::json!("raro"),
            serde_json::json!({}),
            serde_json::json!({"items": {"notes": 5}}),
        ] {
            let w = weird.clone();
            let odd = move |_: serde_json::Value| {
                let w = w.clone();
                async move { Ok::<_, String>(w) }
            };
            let out = sync_with(&a, odd).await;
            assert!(out.error.is_some() && !out.learned, "{weird}");
        }
        assert_eq!(std::fs::read(&a.path).unwrap(), before);
    }

    /// Cada cambio de aquí (por la API) se avisa, para mandarlo a los demás; lo que llega de otro
    /// equipo, no (ya lo manda él), ni lo que no cambia nada.
    #[tokio::test]
    async fn local_changes_are_announced() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, _), (b, _)] = two(dir.path());
        let mut changes = a.subscribe();
        let id = a.add_note("una").unwrap();
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        a.put_call("c1", CallKind::Resumen, "r").unwrap();
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        a.put_call("c1", CallKind::Bitacora, "tarde").unwrap();
        let _ = a.add_note(" ");
        assert_eq!(a.delete_note(99), Ok(false));
        assert!(!changes.has_changed().unwrap());
        assert_eq!(a.delete_note(id), Ok(true));
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();

        b.add_note("de b").unwrap();
        assert!(sync(&a, &b).await);
        sync(&b, &a).await;
        assert!(!changes.has_changed().unwrap());
        assert_eq!(texts(&a.get().unwrap()), vec!["de b"]);
    }

    /// Un equipo con el reloj dos días adelantado: lo suyo no entra en el otro (va más de un día
    /// por delante) y no se queda mandándolo vuelta tras vuelta, pida quien pida. Cuando el reloj
    /// del otro llega, entra.
    #[tokio::test]
    async fn a_clock_two_days_ahead_does_not_loop() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, ca), (b, cb)] = two(dir.path());
        set(&ca, 10 * DAY_MS);
        set(&cb, 12 * DAY_MS);
        b.add_note("del futuro").unwrap();
        b.put_call("c1", CallKind::Resumen, "r").unwrap();
        a.add_note("de ahora").unwrap();
        for (from, to) in [(&b, &a), (&a, &b)] {
            let rounds = Arc::new(AtomicU64::new(0));
            let _ = sync_with(from, link(to.clone(), rounds.clone())).await;
            assert!(rounds.load(Ordering::SeqCst) <= 2, "{rounds:?} vueltas");
        }
        assert_eq!(texts(&a.get().unwrap()), vec!["de ahora"]);
        assert_eq!(a.get().unwrap().calls, vec![]);
        assert_eq!(texts(&b.get().unwrap()), vec!["de ahora", "del futuro"]);
        set(&ca, 12 * DAY_MS);
        sync(&a, &b).await;
        assert_eq!(a.get().unwrap(), b.get().unwrap());

        // Lo que ya está en el fichero y va más de un día por delante (el reloj volvió atrás)
        // tampoco sale: igual que si llegara de otro equipo.
        set(&ca, 10 * DAY_MS);
        assert_eq!(texts(&a.get().unwrap()), vec!["de ahora"]);
        assert_eq!(a.get().unwrap().calls, vec![]);
    }

    /// Una nota con id 0 no vale (los ids van desde 1), ni en el fichero ni de otro equipo.
    #[test]
    fn note_id_zero_is_not_valid() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        std::fs::write(
            &file,
            r#"{"version": 2, "notes": [{"id": 0, "text": "cero", "at": 1}, {"id": 5, "text": "cinco", "at": 2}]}"#,
        )
        .unwrap();
        let (m, _) = mem(dir.path());
        assert_eq!(texts(&m.get().unwrap()), vec!["cinco"]);
        let req: SyncRequest = serde_json::from_value(serde_json::json!({
            "items": {"notes": [{"id": 0, "text": "otro cero", "at": 3}]},
        }))
        .unwrap();
        m.answer(req).unwrap();
        assert_eq!(texts(&m.get().unwrap()), vec!["cinco"]);
    }

    /// Al juntar no se pierden notas: hasta 100 (aunque aquí no se apunte una más pasadas las
    /// 50). Si aun así sobran, se van las más viejas.
    #[tokio::test]
    async fn joining_keeps_up_to_100_notes() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, ca), (b, cb)] = two(dir.path());
        for i in 0..MAX_NOTES as u64 {
            set(&ca, 1000 + i);
            a.add_note(&format!("a{i}")).unwrap();
            set(&cb, 2000 + i);
            b.add_note(&format!("b{i}")).unwrap();
        }
        sync(&a, &b).await;
        let s = a.get().unwrap();
        assert_eq!(s, b.get().unwrap());
        assert_eq!(s.notes.len(), 2 * MAX_NOTES);
        assert_eq!(a.add_note("una más"), Err(MemoryError::Full));
        let (c, cc) = mem_from(&dir.path().join("c"), 5001);
        let c = Arc::new(c);
        for i in 0..10u64 {
            set(&cc, 3000 + i);
            c.add_note(&format!("c{i}")).unwrap();
        }
        sync(&a, &c).await;
        let s = a.get().unwrap();
        assert_eq!(s, c.get().unwrap());
        assert_eq!(s.notes.len(), MAX_JOINED_NOTES);
        assert_eq!(s.notes[0].text, "a10");
        assert_eq!(s.notes[MAX_JOINED_NOTES - 1].text, "c9");
    }

    /// Olvidarlo todo llega a todos los equipos: se va lo de antes (notas, llamadas y lápidas),
    /// también lo que traiga después un equipo que aún no se había enterado; lo de después se
    /// queda.
    #[tokio::test]
    async fn forgetting_everything_reaches_every_machine() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, _), (b, cb)] = two(dir.path());
        let (c, cc) = mem_from(&dir.path().join("c"), 5001);
        let c = Arc::new(c);
        a.add_note("vieja").unwrap();
        a.put_call("c1", CallKind::Resumen, "r").unwrap();
        let borrada = a.add_note("borrada").unwrap();
        a.delete_note(borrada).unwrap();
        sync(&b, &a).await;
        sync(&c, &a).await;

        let changes = b.subscribe();
        set(&cb, 2000);
        b.forget_all().unwrap();
        assert!(changes.has_changed().unwrap());
        assert_eq!(b.get().unwrap(), Snapshot::default());
        // Lo que se apunta después, aunque sea en el mismo milisegundo, se queda.
        b.add_note("nueva").unwrap();
        sync(&a, &b).await;
        assert_eq!(texts(&a.get().unwrap()), vec!["nueva"]);
        assert_eq!(a.get().unwrap().calls, vec![]);

        // C no se había enterado: lo suyo de antes no vuelve, lo de después sí, y se entera.
        set(&cc, 3000);
        c.put_call("c2", CallKind::Bitacora, "después").unwrap();
        sync(&c, &a).await;
        assert_eq!(a.get().unwrap(), c.get().unwrap());
        assert_eq!(texts(&c.get().unwrap()), vec!["nueva"]);
        let ids: Vec<String> = c.get().unwrap().calls.into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["c2"]);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&c.path).unwrap()).unwrap();
        assert_eq!(raw["cleared_at"], 2000);
        assert_eq!(raw["forgotten"], serde_json::json!([]));
    }

    /// Dos equipos con la misma nota y la misma llamada (id y hora) pero distinto texto (un
    /// fichero tocado a mano): el resumen lo ve y acaban igual, con el texto que gana al juntar.
    #[tokio::test]
    async fn the_digest_tells_texts_apart() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, _), (b, _)] = two(dir.path());
        for (m, t) in [(&a, "uno"), (&b, "dos")] {
            let raw = serde_json::json!({
                "version": VERSION,
                "notes": [{"id": 7, "text": t, "at": 5}],
                "calls": [{"id": "c1", "at": 5, "kind": "resumen", "text": t}],
            });
            std::fs::create_dir_all(m.path.parent().unwrap()).unwrap();
            std::fs::write(&m.path, raw.to_string()).unwrap();
        }
        sync(&b, &a).await;
        let s = a.get().unwrap();
        assert_eq!(s, b.get().unwrap());
        assert_eq!(texts(&s), vec!["uno"]);
        assert_eq!(s.calls[0].text, "uno");
    }

    /// Si falla una vuelta después de haber aprendido algo, lo aprendido cuenta (para mandarlo a
    /// los demás), y se dice el error.
    #[tokio::test]
    async fn a_failed_round_keeps_what_was_learned() {
        let dir = tempfile::tempdir().unwrap();
        let [(a, _), (b, _)] = two(dir.path());
        a.add_note("de a").unwrap();
        b.add_note("de b").unwrap();
        let rounds = AtomicU64::new(0);
        let flaky = |params: serde_json::Value| {
            let n = rounds.fetch_add(1, Ordering::SeqCst);
            let b = b.clone();
            async move {
                if n > 0 {
                    return Err("se cortó".to_owned());
                }
                let req: SyncRequest = serde_json::from_value(params).unwrap();
                Ok(serde_json::to_value(b.answer(req).unwrap()).unwrap())
            }
        };
        let out = sync_with(&a, flaky).await;
        assert!(out.learned);
        assert_eq!(out.error.as_deref(), Some("se cortó"));
        assert_eq!(texts(&a.get().unwrap()), vec!["de a", "de b"]);
    }
}
