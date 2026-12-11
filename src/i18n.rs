//! El idioma de lo que la API manda a la app y a la web para enseñar (errores, avisos). nido
//! escribe sus mensajes en español; si la petición no prefiere español (`Accept-Language`), salen
//! en inglés, traducidos en la frontera con [`tr`]. La terminal no pasa por aquí, salvo lo que
//! leen otros programas (`nido clip`, con [`env_lang`]).
//!
//! El idioma va con la tarea de la petición (`LANG`): lo pone [`lang_layer`] y lo leen [`lang`] y
//! [`tr`]. Lo que no corre en esa tarea (`spawn_blocking`, `on_upgrade`, tareas de fondo) no lo
//! ve: se traduce al devolverlo, en el handler, o se le pasa con [`scope`].

use std::future::Future;

use axum::extract::Request;
use axum::http::header;
use axum::middleware::Next;
use axum::response::Response;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Es,
    En,
}

tokio::task_local! {
    static LANG: Lang;
}

/// El idioma de la petición en curso; fuera de una, inglés.
pub fn lang() -> Lang {
    LANG.try_with(|l| *l).unwrap_or(Lang::En)
}

/// Corre `f` con este idioma (para lo que sale de la tarea de la petición, como un WebSocket).
pub async fn scope<F: Future>(lang: Lang, f: F) -> F::Output {
    LANG.scope(lang, f).await
}

/// El idioma de la terminal, para las órdenes que leen otros programas (`nido clip`, que corre
/// en una sesión y lee Claude): `Es` si el primero de `LC_ALL`, `LC_MESSAGES` y `LANG` que tenga
/// valor es español (`es_ES.UTF-8`…); si no, `En`.
pub fn env_lang() -> Lang {
    lang_of_env(|k| std::env::var(k).ok())
}

fn lang_of_env(get: impl Fn(&str) -> Option<String>) -> Lang {
    let value = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|k| get(k).filter(|v| !v.is_empty()))
        .unwrap_or_default();
    let primary = value.split(['_', '-', '.', '@']).next().unwrap_or("");
    if primary.eq_ignore_ascii_case("es") {
        Lang::Es
    } else {
        Lang::En
    }
}

/// `msg` en `lang`: tal cual en español; si no, su traducción.
pub fn in_lang(lang: Lang, msg: &str) -> String {
    match lang {
        Lang::Es => msg.to_owned(),
        Lang::En => english(msg),
    }
}

/// `Es` si el idioma preferido (el de más `q`; a igualdad, el primero) es español (`es`,
/// `es-ES`…); si no, `En`.
pub fn parse_accept_language(h: &str) -> Lang {
    let mut best: Option<(f32, &str)> = None;
    for part in h.split(',') {
        let mut it = part.split(';');
        let tag = it.next().unwrap_or("").trim();
        if tag.is_empty() || tag == "*" {
            continue;
        }
        let mut q = 1.0f32;
        for p in it {
            if let Some(v) = p.trim().strip_prefix("q=") {
                q = v.trim().parse().unwrap_or(0.0);
            }
        }
        if q <= 0.0 {
            continue;
        }
        if best.is_none_or(|(bq, _)| q > bq) {
            best = Some((q, tag));
        }
    }
    match best {
        Some((_, tag)) => {
            let primary = tag.split(['-', '_']).next().unwrap_or("");
            if primary.eq_ignore_ascii_case("es") {
                Lang::Es
            } else {
                Lang::En
            }
        }
        None => Lang::En,
    }
}

/// Lee `Accept-Language` y atiende la petición con ese idioma.
pub async fn lang_layer(req: Request, next: Next) -> Response {
    let lang = req
        .headers()
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map_or(Lang::En, parse_accept_language);
    LANG.scope(lang, next.run(req)).await
}

/// El mensaje en el idioma de la petición: tal cual en español; si no, su traducción (o el
/// original, si no está en la tabla).
pub fn tr(msg: &str) -> String {
    match lang() {
        Lang::Es => msg.to_owned(),
        Lang::En => english(msg),
    }
}

/// Traduce al inglés con la tabla. Si casan varios patrones, el de más texto fijo (el más
/// concreto: «no existe la carpeta {}» antes que «no existe {}»). Lo que captura cada hueco
/// también se traduce, por si es otro mensaje de nido (rutas, nombres y errores del sistema no
/// casan con nada y se quedan como vienen).
pub fn english(msg: &str) -> String {
    let mut best: Option<(usize, &str, Vec<&str>)> = None;
    for (pattern, template) in TABLE {
        let pieces: Vec<&str> = pattern.split("{}").collect();
        let fixed: usize = pieces.iter().map(|p| p.len()).sum();
        if best.as_ref().is_some_and(|(f, _, _)| *f >= fixed) {
            continue;
        }
        if let Some(caps) = matches(&pieces, msg) {
            best = Some((fixed, template, caps));
        }
    }
    match best {
        Some((_, template, caps)) => {
            let caps: Vec<String> = caps.into_iter().map(english).collect();
            fill(template, &caps)
        }
        None => msg.to_owned(),
    }
}

/// Casa `msg` con los trozos fijos de un patrón (separados por los huecos): devuelve lo que
/// queda en cada hueco (nunca vacío). Prueba cada aparición del trozo siguiente, de la primera a
/// la última, hasta que el resto case.
fn matches<'a>(pieces: &[&str], msg: &'a str) -> Option<Vec<&'a str>> {
    let (first, rest) = pieces.split_first()?;
    let msg = msg.strip_prefix(first)?;
    let mut caps = Vec::with_capacity(rest.len());
    if fill_holes(rest, msg, &mut caps) {
        Some(caps)
    } else {
        None
    }
}

fn fill_holes<'a>(pieces: &[&str], msg: &'a str, caps: &mut Vec<&'a str>) -> bool {
    let Some((next, rest)) = pieces.split_first() else {
        return msg.is_empty();
    };
    if rest.is_empty() {
        // El último hueco llega hasta el trozo final.
        return match msg.strip_suffix(next) {
            Some(c) if !c.is_empty() => {
                caps.push(c);
                true
            }
            _ => false,
        };
    }
    if next.is_empty() {
        return false; // dos huecos seguidos: no se sabe dónde partir
    }
    // Al menos un carácter en el hueco.
    let Some(start) = msg.chars().next().map(char::len_utf8) else {
        return false;
    };
    let mut from = start;
    while let Some(i) = msg[from..].find(next) {
        let at = from + i;
        caps.push(&msg[..at]);
        if fill_holes(rest, &msg[at + next.len()..], caps) {
            return true;
        }
        caps.pop();
        from = at + msg[at..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// La plantilla con `{0}`, `{1}`… cambiados por lo capturado.
fn fill(template: &str, caps: &[String]) -> String {
    let mut out =
        String::with_capacity(template.len() + caps.iter().map(String::len).sum::<usize>());
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        match (digits, after.as_bytes().get(digits)) {
            (1.., Some(b'}')) => {
                let n: usize = after[..digits].parse().unwrap_or(usize::MAX);
                out.push_str(caps.get(n).map_or("", String::as_str));
                rest = &after[digits + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// (mensaje en español, como lo escribe el código con `{}` donde va algo variable; inglés con
/// `{0}`, `{1}`… en el orden que pida la frase).
const TABLE: &[(&str, &str)] = &[
    // utebo.rs
    (
        "falta la clave de utebo/ia: ponla en el panel de cuentas",
        "the utebo/ia key is missing: set it in the accounts panel",
    ),
    (
        "la clave de utebo/ia no es válida",
        "the utebo/ia key is not valid",
    ),
    (
        "la clave de utebo/ia tiene que empezar por sk-utebo-",
        "the utebo/ia key must start with sk-utebo-",
    ),
    (
        "ese modelo de utebo/ia no existe",
        "utebo/ia has no such model",
    ),
    ("falta la clave de utebo/ia", "the utebo/ia key is missing"),
    (
        "una sesión de utebo/ia es siempre un Claude nuevo",
        "a utebo/ia session is always a new Claude",
    ),
    ("proveedor desconocido: «{}»", "unknown provider: «{0}»"),
    (
        "una sesión de utebo/ia tiene que ser de Claude",
        "a utebo/ia session must be a Claude one",
    ),
    (
        "no se encuentra el ejecutable de nido",
        "the nido executable cannot be found",
    ),
    (
        "la clave de utebo/ia acaba de cambiar desde otro equipo: vuelve a mirarla",
        "the utebo/ia key has just changed from another machine: check it again",
    ),
    (
        "las sesiones de utebo/ia en marcha ({}) siguen con la clave anterior hasta que se reinicien",
        "the running utebo/ia sessions ({0}) keep the previous key until they restart",
    ),
    (
        "las sesiones de utebo/ia en marcha ({}) siguen con la clave hasta que se reinicien",
        "the running utebo/ia sessions ({0}) keep the key until they restart",
    ),
    (
        "«{}» es un modelo de utebo/ia: open abre sesiones de Claude",
        "«{0}» is a utebo/ia model: open opens Claude sessions",
    ),
    (
        "no se pudo comprobar la clave de utebo/ia: {}",
        "could not check the utebo/ia key: {0}",
    ),
    (
        "no se pudo guardar la clave de utebo/ia: {}",
        "could not save the utebo/ia key: {0}",
    ),
    (
        "no se pudo quitar la clave de utebo/ia: {}",
        "could not remove the utebo/ia key: {0}",
    ),
    ("utebo/ia no contesta", "utebo/ia does not answer"),
    (
        "no se pudo conectar con utebo/ia",
        "could not connect to utebo/ia",
    ),
    ("utebo/ia contestó HTTP {}", "utebo/ia answered HTTP {0}"),
    (
        "utebo/ia contestó algo que no se entiende",
        "utebo/ia answered something that cannot be understood",
    ),
    // server.rs
    ("no existe la carpeta {}", "folder {0} does not exist"),
    ("no se pudo arrancar: {}", "could not start: {0}"),
    (
        "la sesión no arrancó: el programa terminó con el código {}",
        "the session did not start: the program exited with code {0}",
    ),
    (
        "la sesión no arrancó: el programa terminó",
        "the session did not start: the program exited",
    ),
    (
        "la sesión no arrancó: el guardián terminó",
        "the session did not start: the session holder exited",
    ),
    (
        "la sesión no arrancó: ya hay un guardián en {}",
        "the session did not start: there is already a session holder at {0}",
    ),
    (
        "la sesión no arrancó: registro: {}",
        "the session did not start: registry: {0}",
    ),
    ("la sesión no arrancó: {}", "the session did not start: {0}"),
    (
        "no se pudo abrir el historial {}: {}",
        "could not open the history {0}: {1}",
    ),
    (
        "no se pudo parar: su guardián sigue en marcha",
        "could not stop it: its session holder is still running",
    ),
    (
        "la sesión no arrancó: el guardián terminó sin decir por qué",
        "the session did not start: the session holder exited without saying why",
    ),
    (
        "la sesión no llegó a arrancar",
        "the session did not get to start",
    ),
    ("no hay ninguna sesión {}", "there is no session {0}"),
    ("la sesión no está en marcha", "the session is not running"),
    ("la alerta no tiene texto", "the alert has no text"),
    (
        "urgencia no válida: «{}» (low, normal o urgent)",
        "invalid urgency: «{0}» (low, normal or urgent)",
    ),
    ("el guardián cerró", "the session holder closed"),
    (
        "el guardián no respondió",
        "the session holder did not respond",
    ),
    (
        "en esta sesión no hay ningún Claude",
        "there is no Claude in this session",
    ),
    (
        "esa conversación ya no es la actual de la sesión",
        "that conversation is no longer the session's current one",
    ),
    (
        "hay que buscar al menos 2 caracteres",
        "search for at least 2 characters",
    ),
    (
        "no se pudo guardar el código: {}",
        "could not save the code: {0}",
    ),
    (
        "para formar un grupo, este equipo tiene que estar conectado al hub (nido hub set …)",
        "to form a group, this machine has to be connected to the hub (nido hub set …)",
    ),
    (
        "para sacar este equipo, hazlo desde otro del grupo",
        "to remove this machine, do it from another one in the group",
    ),
    (
        "ese equipo no está en el grupo",
        "that machine is not in the group",
    ),
    (
        "ese teléfono no está emparejado",
        "that phone is not paired",
    ),
    ("cuenta no válida", "invalid account"),
    (
        "este equipo no está conectado al hub (nido hub)",
        "this machine is not connected to the hub (nido hub)",
    ),
    (
        "el otro equipo usa otro hub ({}); este usa {}",
        "the other machine uses a different hub ({0}); this one uses {1}",
    ),
    (
        "{}: ya no recibe avisos",
        "{0}: no longer receives notifications",
    ),
    (
        "{}: sin conexión con el hub",
        "{0}: not connected to the hub",
    ),
    ("{}: el hub no contestó", "{0}: the hub did not answer"),
    // La voz (`POST /api/v1/voice/token`)
    ("sin conexión con el hub", "not connected to the hub"),
    ("el hub no ofrece voz", "the hub does not offer voice"),
    ("límite de voz", "voice limit reached"),
    (
        "solo un teléfono o una web emparejados pueden llamar",
        "only a paired phone or browser can make a call",
    ),
    // La sesión del hub (`POST /api/v1/hub/session`)
    (
        "el hub no ofrece sesiones",
        "the hub does not offer sessions",
    ),
    ("límite de sesiones", "session limit reached"),
    ("el hub no dio el vale", "the hub did not give the grant"),
    (
        "solo un teléfono o una web emparejados pueden pedir una sesión del hub",
        "only a paired phone or browser can ask for a hub session",
    ),
    // El llavero del tablero (`GET /api/v1/board/keys`)
    (
        "solo un teléfono o una web emparejados pueden pedir las claves del tablero",
        "only a paired phone or browser can get the board keys",
    ),
    (
        "no se pudo guardar la clave del tablero; prueba otra vez",
        "the board key could not be saved; try again",
    ),
    (
        "el llavero del tablero no tiene ninguna clave activa; prueba otra vez",
        "the board keyring has no active key; try again",
    ),
    (
        "no se pudo apuntar qué claves del tablero tiene este dispositivo; prueba otra vez",
        "could not note which board keys this device has; try again",
    ),
    // La memoria de la voz (voice_memory.rs y `/api/v1/voice/memory`)
    (
        "solo un teléfono o una web emparejados pueden usar la memoria de la voz",
        "only a paired phone or browser can use the voice memory",
    ),
    ("no hay esa nota", "no such note"),
    (
        "kind tiene que ser «resumen» o «bitácora»",
        "kind must be “resumen” or “bitácora”",
    ),
    ("la nota está vacía", "the note is empty"),
    (
        "hay {} notas: olvida alguna",
        "there are {0} notes: forget one",
    ),
    (
        "id de llamada no válido: de 1 a {} caracteres entre A-Z, a-z, 0-9, '_' y '-'",
        "invalid call id: 1 to {0} characters from A-Z, a-z, 0-9, '_' and '-'",
    ),
    (
        "no se pudo leer la memoria: {}",
        "could not read the memory: {0}",
    ),
    (
        "no se pudo guardar la memoria: {}",
        "could not save the memory: {0}",
    ),
    (
        "no se entiende ({}) y no se pudo apartar como {}: {}",
        "it can't be understood ({0}) and could not be set aside as {1}: {2}",
    ),
    // La carpeta de «consultas» (`POST /api/v1/voice/consultas`)
    (
        "no se pudo preparar la carpeta de consultas: {}",
        "could not prepare the consultas folder: {0}",
    ),
    ("{} no es una carpeta", "{0} is not a folder"),
    // mcp_api.rs
    (
        "la API del MCP solo va con el token de este equipo",
        "the MCP API only takes this machine's token",
    ),
    (
        "no se llamó desde una sesión de nido",
        "not called from a nido session",
    ),
    ("no hay ninguna herramienta {}", "there is no tool {0}"),
    ("argumentos no válidos: {}", "invalid arguments: {0}"),
    ("no existe esa sesión", "no such session"),
    ("modelo no válido: {}", "invalid model: {0}"),
    ("falta el mensaje", "the prompt is missing"),
    (
        "el mensaje pasa de {} KB",
        "the prompt is longer than {0} KB",
    ),
    (
        "no es el Claude de esta sesión",
        "not this session's claude",
    ),
    (
        "solo puedes contestar las sesiones que abriste",
        "you can only answer sessions you opened",
    ),
    (
        "solo puedes cerrar las sesiones que abriste",
        "you can only close sessions you opened",
    ),
    (
        "solo puedes renombrarte a ti misma o a las sesiones que abriste",
        "you can only rename yourself or sessions you opened",
    ),
    // La sesión privilegiada.
    (
        "solo una sesión privilegiada puede usar «{}»",
        "only a privileged session can use “{0}”",
    ),
    (
        "no puedes hacerlo sobre ti misma",
        "you cannot do that to yourself",
    ),
    (
        "una sesión privilegiada no puede actuar sobre otra privilegiada",
        "a privileged session cannot act on another privileged session",
    ),
    (
        "la pantalla pregunta si confiar en la carpeta: eso solo lo contesta el usuario",
        "the screen asks whether to trust the folder: only the user answers that",
    ),
    ("faltan las teclas", "the keys are missing"),
    ("más de {} pasos de teclas", "more than {0} key steps"),
    ("tecla desconocida: «{}»", "unknown key: “{0}”"),
    (
        "un trozo de texto vacío o solo con caracteres de control",
        "a piece of text that is empty or only has control characters",
    ),
    (
        "cada paso lleva key o text, uno de los dos",
        "each step has key or text, exactly one of them",
    ),
    (
        "solo una sesión de Claude puede ser privilegiada",
        "only a Claude session can be privileged",
    ),
    (
        "la sesión de consultas de la voz no puede ser privilegiada",
        "the voice's queries session cannot be privileged",
    ),
    (
        "una sesión de utebo/ia no puede ser privilegiada",
        "a utebo/ia session cannot be privileged",
    ),
    (
        "está trabajando: reiniciarla cortaría su turno",
        "it is working: restarting it would cut its turn short",
    ),
    (
        "esa sesión es privilegiada: solo el usuario puede actuar sobre ella",
        "that session is privileged: only the user can act on it",
    ),
    ("solo sobre sesiones de Claude", "only on Claude sessions"),
    (
        "«{}» no vale en una sesión de utebo/ia: su Claude lleva la clave de utebo/ia en el \
         entorno",
        "“{0}” does not work on a utebo/ia session: its Claude has the utebo/ia key in its \
         environment",
    ),
    (
        "«{}» solo vale en una sesión que es Claude directamente, sin una shell detrás",
        "“{0}” only works on a session that runs Claude itself, not a shell",
    ),
    (
        "Claude aún no está listo: no se ve su caja de escribir ni un menú",
        "Claude is not ready yet: neither its input box nor a menu is on screen",
    ),
    (
        "la marca de privilegiada solo la cambia el usuario, desde fuera de una sesión de nido: la \
         web, la app o una terminal que no sea de nido",
        "only the user can change the privileged mark, from outside a nido session: the web, the \
         app or a terminal that is not nido's",
    ),
    (
        "la sesión acaba de arrancar: vuelve a intentarlo",
        "the session has just started: try again",
    ),
    (
        "la pantalla parece preguntar si confiar en la carpeta (puede ser texto citado): mientras \
         se vea, ni `type` ni `keys`",
        "the screen seems to ask whether to trust the folder (it may be quoted text): while it \
         shows, neither `type` nor `keys`",
    ),
    (
        "{} (la sesión se ha quedado parada)",
        "{0} (the session has been left stopped)",
    ),
    (
        "la sesión no llegó a arrancar (la marca ya está cambiada: arrancará con ella)",
        "the session did not come up (the mark is already changed: it will start with it)",
    ),
    (
        "la sesión espera a que el usuario confíe en la carpeta {}; solo el usuario puede hacerlo (ya se le ha avisado)",
        "the session is waiting for the user to trust the folder {0}; only the user can do that (they have been told)",
    ),
    (
        "la sesión espera a que el usuario confíe en la carpeta {}; solo el usuario puede hacerlo",
        "the session is waiting for the user to trust the folder {0}; only the user can do that",
    ),
    (
        "falta la opción o el texto",
        "the option or the text is missing",
    ),
    (
        "no hay ninguna pregunta pendiente",
        "no question is pending",
    ),
    (
        "la pregunta no admite texto libre",
        "the pending question has no free-text field",
    ),
    (
        "el modelo pasa de {} caracteres",
        "the model is longer than {0} characters",
    ),
    ("falta el texto", "the text is missing"),
    ("el texto pasa de {} KB", "the text is longer than {0} KB"),
    (
        "no puedes mandarte mensajes a ti misma",
        "you cannot send a message to yourself",
    ),
    // Las suscripciones.
    (
        "evento desconocido «{}» (son: {})",
        "unknown event “{0}” (they are: {1})",
    ),
    ("evento desconocido «{}»", "unknown event “{0}”"),
    ("falta al menos un evento", "at least one event is needed"),
    (
        "no puedes suscribirte a ti misma",
        "you cannot subscribe to yourself",
    ),
    (
        "ya tienes {} suscripciones en ese equipo: da de baja alguna",
        "you already have {0} subscriptions on that machine: end some of them",
    ),
    (
        "da id o session, no los dos",
        "give id or session, not both",
    ),
    ("falta id o session", "id or session is missing"),
    (
        "no tienes ninguna suscripción con ese id",
        "you have no subscription with that id",
    ),
    (
        "esta sesión no puede recibir avisos: no tiene channel ({})",
        "this session cannot receive notices: it has no channel ({0})",
    ),
    (
        "esa sesión no puede recibir avisos: no tiene channel ({})",
        "that session cannot receive notices: it has no channel ({0})",
    ),
    (
        "el nombre {} está reservado: lo usa nido para sus avisos",
        "the name {0} is reserved: nido uses it for its notices",
    ),
    // quota_wait.rs
    (
        "wait_quota solo vale para la sesión que la llama",
        "wait_quota only works for the session that calls it",
    ),
    (
        "apuntada: nido te despertará una vez, con un mensaje suyo (o escribiendo «continúa»), \
         cuando la cuenta de Claude de este equipo vuelva a tener uso; ya puedes pararte",
        "noted: nido will wake you once, with a message of its own (or by typing «continúa»), \
         when this machine's Claude account has usage again; you can stop now",
    ),
    (
        "no aplica: las cuentas de Claude están desactivadas en este nido (NIDO_ACCOUNTS=off)",
        "does not apply: Claude accounts are disabled on this nido (NIDO_ACCOUNTS=off)",
    ),
    (
        "no aplica: esta sesión no usa la cuenta de Claude por defecto de este equipo, que es \
         la que nido mide y cambia",
        "does not apply: this session does not use this machine's default Claude account, \
         which is the one nido measures and switches",
    ),
    (
        "«{}» no se puede pedir desde otro equipo",
        "“{0}” cannot be requested from another machine",
    ),
    (
        "falta la sesión que llama",
        "the calling session is missing",
    ),
    (
        "sesión que llama no válida: {}",
        "invalid calling session: {0}",
    ),
    (
        "esa sesión no es de este equipo",
        "that session is not on this machine",
    ),
    ("«{}» no es este equipo", "“{0}” is not this machine"),
    (
        "la sesión que llama no puede ser de este equipo",
        "the calling session cannot be on this machine",
    ),
    (
        "demasiadas sesiones abiertas desde ese equipo; cierra alguna",
        "too many sessions opened from that machine; close some",
    ),
    (
        "demasiadas sesiones abiertas con open en este equipo; cierra alguna",
        "too many sessions opened with open on this machine; close some",
    ),
    // start y stop
    (
        "está trabajando (o tiene una pregunta pendiente): para pararla igualmente, force: true",
        "it is working (or has a pending question): to stop it anyway, force: true",
    ),
    (
        "tiene subagentes u órdenes en segundo plano: para pararla igualmente, force: true",
        "it has subagents or commands running in the background: to stop it anyway, force: true",
    ),
    (
        "una sesión no puede pararse a sí misma",
        "a session cannot stop itself",
    ),
    ("ya estaba parada", "it was already stopped"),
    ("ya estaba en marcha", "it was already running"),
    // server.rs (canal «peer»)
    (
        "«{}» no es ningún equipo del grupo",
        "“{0}” is not a machine in the group",
    ),
    (
        "hay varios equipos «{}» en el grupo: usa su id",
        "there are several machines “{0}” in the group: use its id",
    ),
    (
        "esa sesión no admite mensajes (no tiene channel)",
        "this session does not accept messages (no channel)",
    ),
    (
        "esa sesión no admite mensajes (no tiene channel): la organización de su cuenta de Claude no permite channels (channelsEnabled)",
        "this session does not accept messages (no channel): the organization of its Claude account does not allow channels (channelsEnabled)",
    ),
    (
        "esa sesión no admite mensajes (no tiene channel): su Claude no tiene el MCP de nido",
        "this session does not accept messages (no channel): its Claude does not have nido's MCP server",
    ),
    (
        "esa sesión no admite mensajes (no tiene channel): su Claude no está en marcha",
        "this session does not accept messages (no channel): its Claude is not running",
    ),
    (
        "esa sesión no admite mensajes (no tiene channel): su Claude Code es anterior a los channels",
        "this session does not accept messages (no channel): its Claude Code predates channels",
    ),
    (
        "esa sesión no admite mensajes ahora (no tiene channel): Claude Code pasó su conversación a un trabajo en segundo plano, que no tiene el channel de nido; prueba otra vez cuando esté de nuevo en primer plano",
        "this session does not accept messages now (no channel): Claude Code moved its conversation to a background job, which does not have nido's channel; try again when it is back in the foreground",
    ),
    ("no encuentro claude", "claude not found"),
    ("claude no ha contestado", "claude did not answer"),
    (
        "el demonio sigue en la sesión",
        "the daemon is still in the session",
    ),
    (
        "no se pudo sacar de la sesión el demonio de Claude Code ({}): al pararla se paran también los trabajos en segundo plano de las demás sesiones",
        "could not move Claude Code's daemon out of the session ({0}): stopping it also stops the background jobs of the other sessions",
    ),
    ("id de trabajo no válido: {}", "invalid job id: {0}"),
    ("claude stop {}: {}", "claude stop {0}: {1}"),
    (
        "el trabajo {} sigue en marcha tras claude stop",
        "job {0} is still running after claude stop",
    ),
    (
        "no se pudo parar el trabajo en segundo plano {} de Claude Code ({}): sigue en marcha, y su conversación no se retomará mientras siga",
        "could not stop Claude Code's background job {0} ({1}): it is still running, and its conversation will not be resumed while it is",
    ),
    (
        "su conversación sigue en el trabajo en segundo plano {} de Claude Code, que no se pudo parar: {}",
        "its conversation is still in Claude Code's background job {0}, which could not be stopped: {1}",
    ),
    (
        "la bandeja de esa sesión está llena",
        "the inbox of that session is full",
    ),
    (
        "entregado; la sesión decide si lo atiende",
        "delivered; the session decides whether to act on it",
    ),
    (
        "en cola; se entregará cuando arranque la sesión",
        "queued; it will be delivered when the session starts",
    ),
    (
        "en cola; se entregará cuando arranque la sesión, y ella decide si lo atiende",
        "queued; it will be delivered when the session starts, and the session decides \
         whether to act on it",
    ),
    (
        "en cola; se entregará cuando la sesión acabe de arrancar",
        "queued; it will be delivered when the session has finished starting",
    ),
    (
        "en cola; se entregará cuando la sesión acabe de arrancar, y ella decide si lo atiende",
        "queued; it will be delivered when the session has finished starting, and the \
         session decides whether to act on it",
    ),
    // auth.rs
    (
        "falta el token o no es válido",
        "the token is missing or not valid",
    ),
    (
        "La API de nido solo se atiende en este equipo",
        "The nido API is only served on this machine",
    ),
    ("Host no permitido", "Host not allowed"),
    // registry.rs
    (
        "nombre no válido: {} (letras, números, «-», «_» o «.»; hasta 64)",
        "invalid name: {0} (letters, numbers, “-”, “_” or “.”; up to 64)",
    ),
    (
        "carpeta no válida: {} (hasta 64 caracteres, sin «/»)",
        "invalid folder: {0} (up to 64 characters, no “/”)",
    ),
    (
        "ya hay una sesión llamada {}",
        "there is already a session called {0}",
    ),
    // browse.rs
    ("«{}» no es una ruta completa", "“{0}” is not a full path"),
    ("no existe {}", "{0} does not exist"),
    ("sin permiso para ver {}", "no permission to view {0}"),
    ("no se puede ver {}: {}", "cannot view {0}: {1}"),
    // upload.rs
    ("archivo vacío", "empty file"),
    ("no se pudo guardar: {}", "could not save: {0}"),
    // accounts.rs
    (
        "las cuentas de Claude están desactivadas en este nido (NIDO_ACCOUNTS=off)",
        "Claude accounts are disabled on this nido (NIDO_ACCOUNTS=off)",
    ),
    ("no hay ninguna cuenta así", "there is no such account"),
    (
        "La cuenta {} ya es la activa.",
        "Account {0} is already the active one.",
    ),
    (
        "la sesión guardada de la cuenta {} ya no vale: vuelve a entrar en ella",
        "the saved session of account {0} is no longer valid: sign in to it again",
    ),
    (
        "no hay sesión guardada de esa cuenta",
        "there is no saved session for that account",
    ),
    (
        "no hay sesión guardada de esta cuenta",
        "there is no saved session for this account",
    ),
    (
        "la sesión guardada está incompleta",
        "the saved session is incomplete",
    ),
    (
        "la sesión guardada no se puede renovar",
        "the saved session cannot be renewed",
    ),
    (
        "no se pudo guardar la sesión renovada: {}",
        "could not save the renewed session: {0}",
    ),
    (
        "la sesión ha caducado: hay que volver a entrar",
        "the session has expired: you need to sign in again",
    ),
    (
        "no se pudo renovar la sesión: {}",
        "could not renew the session: {0}",
    ),
    (
        "no se pudo cambiar la cuenta de Claude: {}",
        "could not switch Claude's account: {0}",
    ),
    (
        "no se pudo guardar la sesión de la cuenta {}: {}",
        "could not save the session of account {0}: {1}",
    ),
    (
        "ese código es de otro inicio de sesión: abre el enlace de este",
        "that code belongs to another sign-in: open this one's link",
    ),
    (
        "falta el final del código (lo que va tras «#»): cópialo entero",
        "the end of the code is missing (the part after “#”): copy all of it",
    ),
    (
        "ese inicio de sesión ya no vale (caducó o ya se usó): vuelve a empezar",
        "that sign-in is no longer valid (it expired or was already used): start again",
    ),
    (
        "Claude no dice de quién es la cuenta",
        "Claude does not say whose account it is",
    ),
    (
        "no se pudo poner la sesión a Claude: {}",
        "could not hand the session to Claude: {0}",
    ),
    (
        "no se pudo guardar la sesión: {}",
        "could not save the session: {0}",
    ),
    (
        "es la que usa Claude ahora: cambia antes a otra",
        "it is the one Claude is using now: switch to another one first",
    ),
    ("Anthropic pide esperar", "Anthropic asks to wait"),
    // claude_store.rs
    ("Claude tiene ocupado {}", "Claude is holding {0}"),
    (
        "~/.claude.json no es un objeto",
        "~/.claude.json is not an object",
    ),
    (
        "el llavero no deja leer la cuenta de Claude: {}",
        "the keychain does not allow reading the Claude account: {0}",
    ),
    (
        "el llavero no deja guardar la cuenta de Claude: {}",
        "the keychain does not allow saving the Claude account: {0}",
    ),
    // oauth.rs
    ("falta el código", "the code is missing"),
    (
        "esa dirección no se entiende",
        "that address cannot be understood",
    ),
    (
        "en esa dirección no hay código",
        "there is no code in that address",
    ),
    (
        "el código no está completo: cópialo entero",
        "the code is incomplete: copy all of it",
    ),
    (
        "no se pudo hablar con Claude: {}",
        "could not talk to Claude: {0}",
    ),
    (
        "Claude no acepta ese código (¿caducado o ya usado?): vuelve a empezar",
        "Claude does not accept that code (expired or already used?): start again",
    ),
    (
        "Claude no ha dado la sesión ({}, {})",
        "Claude did not grant the session ({0}, {1})",
    ),
    (
        "Claude no ha dado la sesión ({})",
        "Claude did not grant the session ({0})",
    ),
    (
        "Claude ha contestado algo que no se entiende",
        "Claude replied with something that cannot be understood",
    ),
    ("respuesta que no se entiende", "unintelligible response"),
    (
        "no se pudo pedir el perfil: {}",
        "could not request the profile: {0}",
    ),
    (
        "no se pudo pedir el perfil ({})",
        "could not request the profile ({0})",
    ),
    (
        "el perfil no se entiende",
        "the profile cannot be understood",
    ),
    // group.rs
    (
        "no es un código de grupo de nido (nido://group?…)",
        "this is not a nido group code (nido://group?…)",
    ),
    (
        "al código le falta «{}» o no es válido",
        "the code is missing “{0}” or it is not valid",
    ),
    ("al código le falta el hub", "the code is missing the hub"),
    (
        "al código le falta el equipo",
        "the code is missing the machine",
    ),
    (
        "el código ha caducado: genera otro con «nido group invite»",
        "the code has expired: generate another one with “nido group invite”",
    ),
    // e2e.rs
    (
        "el otro equipo no aceptó (¿código usado o caducado?)",
        "the other machine did not accept (code used or expired?)",
    ),
    (
        "sin conexión o versión antigua",
        "no connection or old version",
    ),
    ("la respuesta es demasiado grande", "the reply is too large"),
    (
        "la petición es demasiado grande",
        "the request is too large",
    ),
    (
        "petición caducada o repetida",
        "expired or repeated request",
    ),
    (
        "respuesta no válida del otro equipo",
        "invalid reply from the other machine",
    ),
    ("petición no válida: {}", "invalid request: {0}"),
    (
        "este equipo no atiende peticiones de otros",
        "this machine does not take requests from others",
    ),
    // hub.rs
    (
        "la dirección del hub tiene que empezar por wss:// o https://",
        "the hub address has to start with wss:// or https://",
    ),
    (
        "la dirección tiene que ser ip:puerto (por ejemplo 203.0.113.5:443)",
        "the address has to be ip:port (for example 203.0.113.5:443)",
    ),
    ("el hub no contesta", "the hub does not answer"),
    ("no hay hub configurado", "no hub is configured"),
    (
        "el otro equipo cerró sin contestar",
        "the other machine closed without answering",
    ),
    (
        "el otro equipo no contesta",
        "the other machine does not answer",
    ),
    ("reto no válido", "invalid challenge"),
    (
        "el hub no mandó el reto",
        "the hub did not send the challenge",
    ),
    ("el hub no dio el id", "the hub did not give the id"),
    (
        "el hub no aceptó la firma ({})",
        "the hub did not accept the signature ({0})",
    ),
    (
        "el hub no aceptó la firma ()",
        "the hub did not accept the signature",
    ),
    // ipc.rs
    (
        "la tubería de la sesión está ocupada",
        "the session pipe is busy",
    ),
    // prompt.rs (contestar a Claude)
    (
        "no hay ningún formulario en pantalla",
        "there is no form on screen",
    ),
    ("el formulario ha desaparecido", "the form has disappeared"),
    (
        "no se despliega la lista de «{}»",
        "the list of “{0}” does not open",
    ),
    (
        "«{}»: no sé qué opción elegir ({})",
        "“{0}”: I don't know which option to choose ({1})",
    ),
    ("no se pudo elegir la opción", "could not choose the option"),
    ("falta «{}»", "“{0}” is missing"),
    (
        "el formulario sigue ahí (¿falta algún campo obligatorio?)",
        "the form is still there (is a required field missing?)",
    ),
    ("el formulario no responde", "the form does not respond"),
    ("el cursor no se mueve", "the cursor does not move"),
    ("no se llega al campo", "cannot reach the field"),
    ("la sesión se ha cerrado", "the session has closed"),
    ("la sesión no contesta", "the session does not answer"),
    (
        "no se ve dónde está el cursor",
        "cannot see where the cursor is",
    ),
    ("el menú ha desaparecido", "the menu has disappeared"),
    (
        "no se pudo llevar el cursor a la opción",
        "could not move the cursor to the option",
    ),
    ("opción sin fila", "option without a row"),
    (
        "en la caja de Claude ya hay algo escrito",
        "there is already something written in Claude's input box",
    ),
    (
        "Claude está esperando una respuesta en un menú: contéstala primero",
        "Claude is waiting for an answer in a menu: answer it first",
    ),
    (
        "el mensaje solo tiene caracteres de control",
        "the message only has control characters",
    ),
    (
        "en pantalla ya no está lo que se confirmó",
        "what was confirmed is no longer on screen",
    ),
    (
        "expect solo vale con option o questions",
        "expect only works with option or questions",
    ),
    (
        "Claude no ha cogido el texto (¿está arrancando?)",
        "Claude did not take the text (is it starting up?)",
    ),
    (
        "Claude no ha cogido el mensaje: sigue en su caja",
        "Claude did not take the message: it is still in its input box",
    ),
    ("Claude ya no propone eso", "Claude no longer suggests that"),
    (
        "Claude no ha escrito la propuesta",
        "Claude did not write the suggestion",
    ),
    ("falta qué opción", "the option is missing"),
    (
        "no hay ningún menú en pantalla",
        "there is no menu on screen",
    ),
    (
        "en pantalla no está la opción «{}»",
        "the option “{0}” is not on screen",
    ),
    (
        "Claude no ha reaccionado a la opción",
        "Claude did not react to the option",
    ),
    (
        "eligió la opción, pero no se pudo mandar el texto",
        "the option was chosen, but the text could not be sent",
    ),
    (
        "eligió la opción, pero Claude espera en otro menú: no se mandó el texto",
        "the option was chosen, but Claude is waiting in another menu: the text was not sent",
    ),
    (
        "en pantalla no está la pregunta «{}»",
        "the question “{0}” is not on screen",
    ),
    (
        "la pregunta «{}» no tiene la opción «{}»",
        "the question “{0}” has no option “{1}”",
    ),
    (
        "falta la respuesta a «{}»",
        "the answer to “{0}” is missing",
    ),
    ("opción sin número", "option without a number"),
    (
        "esta pregunta no admite texto",
        "this question does not accept text",
    ),
    ("no se encuentra «Next»", "“Next” not found"),
    (
        "Claude no ha pasado de la pregunta «{}»",
        "Claude did not move past the question “{0}”",
    ),
    (
        "no se encuentra «Submit answers»",
        "“Submit answers” not found",
    ),
    (
        "no se pudieron mandar las respuestas",
        "the answers could not be sent",
    ),
    // prompt.rs y server.rs: el modo de permisos y el modelo
    (
        "hay un menú o una pregunta en pantalla",
        "there is a menu or a question on screen",
    ),
    (
        "no se entiende el modo en el pie de Claude",
        "Claude's footer does not show a known mode",
    ),
    (
        "Claude no ha cambiado de modo",
        "Claude did not change mode",
    ),
    (
        "no se llega al modo {} con shift+tab",
        "shift+tab does not reach mode {0}",
    ),
    (
        "Claude está trabajando: espera a que termine",
        "Claude is working: wait until it finishes",
    ),
    (
        "no se ve la caja de escribir de Claude",
        "Claude's input box is not visible",
    ),
    ("Claude no ha cogido /model", "Claude did not take /model"),
    (
        "no se abre el menú de /model",
        "the /model menu does not open",
    ),
    (
        "el menú de /model no deja usar un modelo solo en esta sesión",
        "the /model menu does not offer a model for this session only",
    ),
    (
        "en el menú de /model no está «{}»",
        "“{0}” is not in the /model menu",
    ),
    (
        "el menú de /model ha desaparecido",
        "the /model menu has disappeared",
    ),
    (
        "el cursor del menú de /model no se mueve",
        "the cursor in the /model menu does not move",
    ),
    (
        "Claude no ha dicho que cambió el modelo",
        "Claude did not confirm the model change",
    ),
    // prompt.rs: la cola de Claude
    (
        "Claude no tiene mensajes en cola",
        "Claude has no queued messages",
    ),
    (
        "la cola sigue en la pantalla de Claude",
        "the queued messages are still on Claude's screen",
    ),
    (
        "hay algo escrito en la caja de Claude",
        "there is text in Claude's input box",
    ),
    (
        "Claude no ha sacado la cola a la caja",
        "Claude did not move the queued messages to its input box",
    ),
    (
        "no se pudo vaciar la caja de Claude: el texto de la cola sigue en ella (se ve en la terminal)",
        "could not empty Claude's input box: the queued text is still in it (it can be seen in the terminal)",
    ),
    ("falta el modo", "the mode is missing"),
    ("modo desconocido: «{}»", "unknown mode: “{0}”"),
    ("falta el modelo", "the model is missing"),
    // transcript.rs (avisos dentro de la conversación)
    (
        "Claude resumió la conversación para seguir (se le acababa el contexto)",
        "Claude summarized the conversation to keep going (it was running out of context)",
    ),
    ("Tarea en segundo plano: {}", "Background task: {0}"),
    ("Tarea en segundo plano: aviso", "Background task: notice"),
    // deliver.rs y outbox.rs
    ("el texto está vacío", "the text is empty"),
    (
        "no se pudo guardar la copia: {}",
        "could not save the copy: {0}",
    ),
    ("no existe el fichero {}", "file {0} does not exist"),
    ("no se puede leer {}: {}", "cannot read {0}: {1}"),
    ("{} es una carpeta", "{0} is a folder"),
    ("{} no es un fichero normal", "{0} is not a regular file"),
    (
        "{} está en la carpeta de secretos de nido: no se manda",
        "{0} is in nido's secrets folder: not sent",
    ),
    ("{} pasa de 64 MB ({})", "{0} is over 64 MB ({1})"),
    ("{} pasa de 64 KB", "{0} is over 64 KB"),
    // prompt.rs y server.rs: el modo y el modelo
    (
        "en pantalla está el menú de /model: ciérralo desde la terminal (Esc), aquí no se contesta",
        "the /model menu is on screen: close it from the terminal (Esc), it can't be answered from here",
    ),
    (
        "Claude está trabajando en modo plan: espera a que termine para cambiar de modo",
        "Claude is working in plan mode: wait until it finishes to change the mode",
    ),
    (
        "el cuerpo no es JSON válido: {}",
        "the body is not valid JSON: {0}",
    ),
    // nido clip
    (
        "no responde el gestor en {} ({}); ¿está `nido serve` en marcha?",
        "nido is not answering at {0} ({1}); is `nido serve` running?",
    ),
    (
        "enviado al portapapeles ({} KB)",
        "sent to the clipboard ({0} KB)",
    ),
    (
        "falta o no es válida NIDO_SESSION: `nido clip` es para las órdenes de una sesión de nido",
        "NIDO_SESSION is missing or invalid: `nido clip` is for the commands of a nido session",
    ),
    (
        "la entrada no es texto (UTF-8): para mandar un binario, usa send_file",
        "the input is not text (UTF-8): to send a binary file, use send_file",
    ),
    (
        "falta qué mandar: un fichero, o la salida de una orden (`orden | nido clip`)",
        "nothing to send: give a file, or a command's output (`command | nido clip`)",
    ),
    (
        "{} no es texto (UTF-8): para mandarlo, usa send_file",
        "{0} is not text (UTF-8): to send it, use send_file",
    ),
    (
        "hace falta text o path (uno de los dos)",
        "text or path is required (exactly one of them)",
    ),
    ("sesión no válida", "invalid session"),
    ("ese envío ha caducado", "that item has expired"),
    ("no existe ese envío", "no such item"),
    (
        "no se pudo quitar el envío: {}",
        "could not dismiss the item: {0}",
    ),
    (
        "nombre de secreto no válido: {} (letras, números, «.», «_» o «-»; hasta 64)",
        "invalid secret name: {0} (letters, digits, “.”, “_” or “-”; up to 64)",
    ),
    ("falta el motivo", "the reason is missing"),
    (
        "no hay dónde preguntar: ni teléfono ni web emparejados con nido",
        "nowhere to ask: no phone or browser is paired with nido",
    ),
    (
        "esta sesión ya espera otro secreto",
        "this session is already waiting for another secret",
    ),
    (
        "el usuario no quiso dar «{}»",
        "the user declined to give “{0}”",
    ),
    (
        "nadie contestó en 15 minutos",
        "no answer within 15 minutes",
    ),
    (
        "la sesión se cerró mientras esperaba",
        "the session was closed while waiting",
    ),
    (
        "no se pudo guardar el secreto: {}",
        "could not save the secret: {0}",
    ),
    ("petición no válida", "invalid request"),
    ("el secreto está vacío", "the secret is empty"),
    ("el secreto pasa de 16 KB", "the secret is over 16 KB"),
    (
        "ese secreto ya no espera respuesta",
        "that secret is no longer waiting for an answer",
    ),
    ("el secreto ya existe", "the secret already exists"),
    (
        "este dispositivo es demasiado nuevo para aprobar",
        "this device is too new to approve",
    ),
    (
        "el navegador ya no es el que se aprobó: vuelve a intentarlo",
        "the browser is no longer the one that was approved: try again",
    ),
    (
        "solo un teléfono o una web emparejados pueden contestar un secreto",
        "only a paired phone or browser can answer a secret",
    ),
    (
        "solo un teléfono o una web emparejados pueden cerrar su sesión",
        "only a paired phone or browser can sign itself out",
    ),
    (
        "no hay ningún secreto recordado {}",
        "there is no remembered secret {0}",
    ),
    // plan.rs: el plan de fases y tareas
    (
        "estado desconocido \"{}\": vale pending, in_progress, done, skipped, blocked o failed",
        "unknown status \"{0}\": use pending, in_progress, done, skipped, blocked or failed",
    ),
    // Un estado vacío dentro de `phases` llega a nido (el MCP no mira lo de dentro).
    (
        "estado desconocido \"\": vale pending, in_progress, done, skipped, blocked o failed",
        "unknown status \"\": use pending, in_progress, done, skipped, blocked or failed",
    ),
    (
        "id no válido \"{}\": de 1 a 64 letras, dígitos, '.', '_' o '-'",
        "invalid id \"{0}\": 1 to 64 letters, digits, '.', '_' or '-'",
    ),
    // Un hueco nunca casa vacío: el id vacío, aparte.
    (
        "id no válido \"\": de 1 a 64 letras, dígitos, '.', '_' o '-'",
        "invalid id \"\": 1 to 64 letters, digits, '.', '_' or '-'",
    ),
    (
        "demasiadas fases ({}): como mucho {}",
        "too many phases ({0}): at most {1}",
    ),
    (
        "demasiadas tareas ({}): como mucho {}",
        "too many tasks ({0}): at most {1}",
    ),
    ("id repetido \"{}\"", "duplicate id \"{0}\""),
    (
        "la fase \"{}\" no tiene nombre",
        "phase \"{0}\" has no name",
    ),
    (
        "la tarea \"{}\" no tiene nombre",
        "task \"{0}\" has no name",
    ),
    (
        "no hay ninguna tarea \"{}\"; las que hay: {}",
        "task \"{0}\" not found; ids: {1}",
    ),
    // Un plan sin tareas: la lista, vacía.
    (
        "no hay ninguna tarea \"{}\"; las que hay: ",
        "task \"{0}\" not found; the plan has no tasks",
    ),
    (
        "no se pudo guardar el plan: {}",
        "could not save the plan: {0}",
    ),
    (
        "no se pudo borrar el plan: {}",
        "could not delete the plan: {0}",
    ),
    ("esta sesión no tiene plan", "this session has no plan"),
    (
        "no se pudo leer el plan: {}",
        "could not read the plan: {0}",
    ),
    ("la sesión ya no existe", "the session no longer exists"),
    // mcp_api.rs: las herramientas del plan
    ("falta session", "session is missing"),
    (
        "ese equipo no tiene planes (su nido es anterior)",
        "that machine has no plans (its nido is older)",
    ),
    (
        "ese equipo no sabe renombrar sesiones (su nido es anterior)",
        "that machine cannot rename sessions (its nido is older)",
    ),
    // board_tools.rs: las herramientas del tablero
    (
        "este equipo no está conectado a ningún hub: el tablero es de la cuenta del hub (nido hub set …)",
        "this machine is not connected to any hub: the board belongs to the hub account (nido hub set …)",
    ),
    (
        "este equipo aún no tiene id en el hub: prueba en un rato",
        "this machine has no id in the hub yet: try again in a while",
    ),
    (
        "el objeto {} no se puede leer ({}): no se cambia ni se borra",
        "object {0} can't be read ({1}): it is neither changed nor deleted",
    ),
    ("{} no es un proyecto", "{0} is not a project"),
    ("{} no es un objetivo", "{0} is not an objective"),
    ("{} no es de ese proyecto", "{0} is not in that project"),
    (
        "{} cambió de tipo mientras se editaba",
        "{0} changed type while being edited",
    ),
    (
        "el id {} es el principio de varios: {}; da más cifras",
        "id {0} is the start of several: {1}; give more digits",
    ),
    ("no hay ningún proyecto «{}»", "there is no project “{0}”"),
    (
        "no hay ningún proyecto «{}»; los que hay: {}",
        "there is no project “{0}”; these are: {1}",
    ),
    ("no hay ningún objetivo «{}»", "there is no objective “{0}”"),
    (
        "no hay ningún objetivo «{}»; los que hay: {}",
        "there is no objective “{0}”; these are: {1}",
    ),
    (
        "no hay ningún objetivo «{}» en «{}»",
        "there is no objective “{0}” in “{1}”",
    ),
    (
        "no hay ningún objetivo «{}» en «{}»; los que hay: {}",
        "there is no objective “{0}” in “{1}”; these are: {2}",
    ),
    (
        "hay {} proyectos «{}»: {}; usa el id",
        "there are {0} projects “{1}”: {2}; use the id",
    ),
    (
        "hay {} objetivos «{}»: {}; usa el id",
        "there are {0} objectives “{1}”: {2}; use the id",
    ),
    (
        "ya hay un proyecto «{}» ({}): usa otro nombre",
        "there is already a project “{0}” ({1}): use another name",
    ),
    (
        "ya hay un objetivo «{}» ({}): usa otro nombre",
        "there is already an objective “{0}” ({1}): use another name",
    ),
    (
        "el objeto cambió a la vez en otro sitio varias veces seguidas: prueba otra vez",
        "the object was changed elsewhere at the same time, several times in a row: try again",
    ),
    (
        "la cuenta ya tiene el máximo de objetos que caben en el tablero: borra proyectos u \
         objetivos que ya no hagan falta (lo borrado tarda en dejar sitio, y lo archivado cuenta \
         igual)",
        "the account has reached the maximum number of objects the board can hold: delete \
         projects or objectives that are no longer needed (deleted ones take a while to free up \
         space, and archived ones count too)",
    ),
    (
        "el objeto es demasiado grande para el hub: acorta la descripción o la nota",
        "the object is too big for the hub: shorten the description or the note",
    ),
    (
        "demasiadas escrituras en el tablero: prueba en un rato",
        "too many writes to the board: try again in a while",
    ),
    (
        "el hub no acepta la petición del tablero ({})",
        "the hub does not accept the board request ({0})",
    ),
    ("el hub no contestó", "the hub did not answer"),
    (
        "el hub no conoce el tablero (es de antes): hace falta actualizarlo",
        "the hub does not know the board (it is an older one): it needs to be updated",
    ),
    (
        "respuesta del tablero no válida",
        "invalid answer from the board",
    ),
    (
        "no hay clave del tablero: prueba otra vez",
        "there is no board key: try again",
    ),
    (
        "el objeto {} ya no está en el tablero",
        "object {0} is no longer on the board",
    ),
    (
        "demasiado grande: {} bytes (como mucho {}); acorta la descripción o la nota",
        "too big: {0} bytes (at most {1}); shorten the description or the note",
    ),
    (
        "no se pudo cifrar el objeto ({})",
        "could not encrypt the object ({0})",
    ),
    (
        "{} (el borrado se quedó a medias: vuelve a pedirlo para acabar)",
        "{0} (the deletion was left halfway: ask again to finish it)",
    ),
    ("el nombre está vacío", "the name is empty"),
    (
        "el nombre no puede llevar saltos de línea ni caracteres invisibles",
        "the name cannot contain line breaks or invisible characters",
    ),
    (
        "el nombre es demasiado largo (como mucho {} caracteres)",
        "the name is too long (at most {0} characters)",
    ),
    (
        "estado de proyecto desconocido «{}»: active o archived",
        "unknown project state “{0}”: active or archived",
    ),
    (
        "estado de objetivo desconocido «{}»: pending, doing, blocked, done o dropped",
        "unknown objective state “{0}”: pending, doing, blocked, done or dropped",
    ),
    ("para borrar hace falta id", "to delete, give id"),
    (
        "para crear un proyecto hace falta name (o id, para cambiar uno)",
        "to create a project, give name (or id, to change one)",
    ),
    (
        "para crear un objetivo hace falta project (o id, para cambiar uno)",
        "to create an objective, give project (or id, to change one)",
    ),
    (
        "para crear un objetivo hace falta name (o id, para cambiar uno)",
        "to create an objective, give name (or id, to change one)",
    ),
    (
        "para borrar, usa board_delete (si no la tienes, reinicia la sesión: llega con nido \
         0.10.1)",
        "to delete, use board_delete (if you don't have it, restart the session: it comes with \
         nido 0.10.1)",
    ),
    (
        "kind tiene que ser project u objective",
        "kind must be project or objective",
    ),
    (
        "project solo va con kind objective",
        "project only goes with kind objective",
    ),
    (
        "nada que cambiar: da name, desc o state",
        "nothing to change: give name, desc or state",
    ),
    (
        "nada que cambiar: da name, desc, state, note u order",
        "nothing to change: give name, desc, state, note or order",
    ),
    ("order tiene que ser un número", "order must be a number"),
    // Por qué no se puede leer un objeto (`Unreadable`), en los errores
    ("sin su clave", "without its key"),
    ("no se descifra", "does not decrypt"),
    ("no es un objeto", "not an object"),
    ("de un tipo que no se conoce", "of an unknown type"),
    ("no está en el hub", "not in the hub"),
    (
        "el tablero no está disponible: {}",
        "the board is not available: {0}",
    ),
    ("el nido no tiene cuenta", "this nido has no account"),
    // Los navegadores (la extensión nido-chrome; los lee sobre todo el modelo).
    (
        "un navegador emparejado solo puede usar /api/v1/browser",
        "a paired browser can only use /api/v1/browser",
    ),
    (
        "solo una extensión de navegador emparejada (nido browser pair)",
        "only a paired browser extension (nido browser pair)",
    ),
    (
        "No hay ningún navegador emparejado: instala la extensión nido-chrome y ejecuta `nido browser pair`",
        "No browser is paired: install the nido-chrome extension and run `nido browser pair`",
    ),
    (
        "el resultado del navegador pasa de 8 MB (las capturas, mejor en JPEG)",
        "the browser's result is over 8 MB (screenshots are better as JPEG)",
    ),
    (
        "se cortó la conexión con el navegador",
        "the connection to the browser was lost",
    ),
    (
        "el navegador no contestó a tiempo",
        "the browser did not answer in time",
    ),
    ("llamada cancelada", "call cancelled"),
    ("no hay ese trabajo", "no such job"),
    (
        "el navegador {} no está conectado",
        "the browser {0} is not connected",
    ),
    (
        "el navegador {} ({}) no está conectado",
        "the browser {0} ({1}) is not connected",
    ),
    (
        "el navegador {} ({}) no está conectado: {}",
        "the browser {0} ({1}) is not connected: {2}",
    ),
    (
        "este equipo no está conectado al hub",
        "this machine is not connected to the hub",
    ),
    // browser_secrets.rs: secretos para el navegador
    (
        "la extensión de este navegador no admite secretos (actualiza nido-chrome)",
        "this browser's extension does not support secrets (update nido-chrome)",
    ),
    (
        "el equipo del navegador tiene un nido sin secretos para el navegador (actualízalo)",
        "the browser's machine runs a nido without browser secrets (update it)",
    ),
    (
        "ese campo no es de contraseña, usuario ni código de un solo uso: no se escribe un secreto ahí",
        "that field is not a password, username or one-time-code field: no secret is typed there",
    ),
    (
        "el navegador no dijo bien qué campo es",
        "the browser did not describe the field properly",
    ),
    (
        "el usuario no aprobó «{}» para {}",
        "the user did not approve «{0}» for {1}",
    ),
    ("la sesión dejó de esperar", "the session stopped waiting"),
    (
        "«{}» ya espera al usuario; vuelve a intentarlo cuando acabe",
        "«{0}» is already waiting for the user; try again when that ends",
    ),
    (
        "el secreto «{}» ya no existe",
        "the secret «{0}» no longer exists",
    ),
    (
        "nombre de secreto no válido: {} (a-z, 0-9, «_» o «-»; hasta 64)",
        "invalid secret name: {0} (a-z, 0-9, «_» or «-»; up to 64)",
    ),
    ("nombre de secreto no válido", "invalid secret name"),
    ("falta tabId", "tabId is missing"),
    (
        "hace falta ref o coordinate (uno de los dos)",
        "either ref or coordinate is needed (one of them)",
    ),
    (
        "ya hay una llamada con ese id",
        "there is already a call with that id",
    ),
    ("id de llamada no válido", "invalid call id"),
    (
        "«{}» no se puede llamar desde una sesión",
        "«{0}» cannot be called from a session",
    ),
    (
        "falta el valor del secreto",
        "the secret's value is missing",
    ),
    (
        "el secreto ya existe: no se manda su valor",
        "the secret already exists: its value is not sent",
    ),
    ("no hay nada que quitar", "there is nothing to remove"),
    (
        "el navegador {} ya no está emparejado: elige otro con select_browser",
        "the browser {0} is no longer paired: choose another one with select_browser",
    ),
    (
        "ningún navegador del grupo está conectado ahora",
        "no browser of the group is connected now",
    ),
    (
        "hay varios navegadores conectados ({}): elige uno con select_browser",
        "several browsers are connected ({0}): choose one with select_browser",
    ),
    (
        "no hay ningún navegador «{}» en el grupo",
        "there is no browser “{0}” in the group",
    ),
    (
        "hay varios navegadores «{}»: usa su id",
        "there are several browsers “{0}”: use its id",
    ),
    (
        "no hay ningún navegador con ese id",
        "there is no browser with that id",
    ),
    ("nombre no válido", "invalid name"),
    (
        "el equipo de ese navegador ya no está en el grupo",
        "that browser's machine is no longer in the group",
    ),
    (
        "la entrada de la herramienta pasa de 10 MB",
        "the tool's input is over 10 MB",
    ),
    (
        "este equipo no tiene la lista de herramientas",
        "this machine does not have the tool list",
    ),
    (
        "ese navegador no está en este equipo",
        "that browser is not on this machine",
    ),
    (
        "faltan la herramienta o la sesión",
        "the tool or the session is missing",
    ),
    ("falta la entrada subida", "the uploaded input is missing"),
    ("entrada no válida", "invalid input"),
    ("falta el trabajo", "the job is missing"),
    ("trozo no válido", "invalid chunk"),
    (
        "se esperaba el trozo en {}",
        "the chunk at {0} was expected",
    ),
    ("el trabajo no ha acabado", "the job has not finished"),
    ("más allá del final", "past the end"),
    (
        "demasiados trabajos de navegador en curso desde ese equipo",
        "too many browser jobs in progress from that machine",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact() {
        assert_eq!(english("cuenta no válida"), "invalid account");
        assert_eq!(
            english("ese teléfono no está emparejado"),
            "that phone is not paired"
        );
    }

    #[test]
    fn holes() {
        assert_eq!(
            english("no existe /home/ana/x"),
            "/home/ana/x does not exist"
        );
        assert_eq!(
            english("no hay ninguna sesión \"web\""),
            "there is no session \"web\""
        );
        assert_eq!(
            english("no se puede ver /root: Permission denied (os error 13)"),
            "cannot view /root: Permission denied (os error 13)"
        );
        assert_eq!(
            english("Claude no ha dado la sesión (500 Internal Server Error)"),
            "Claude did not grant the session (500 Internal Server Error)"
        );
        assert_eq!(
            english("Claude no ha dado la sesión (400 Bad Request, invalid_request)"),
            "Claude did not grant the session (400 Bad Request, invalid_request)"
        );
    }

    #[test]
    fn background_jobs() {
        assert_eq!(english("no encuentro claude"), "claude not found");
        assert_eq!(
            english("claude stop ab12cd34: claude no ha contestado"),
            "claude stop ab12cd34: claude did not answer"
        );
        assert_eq!(
            english(
                "no se pudo sacar de la sesión el demonio de Claude Code (el demonio sigue en la \
                 sesión): al \
                 pararla se paran también los trabajos en segundo plano de las demás sesiones"
            ),
            "could not move Claude Code's daemon out of the session (the daemon is still in the \
             session): \
             stopping it also stops the background jobs of the other sessions"
        );
        assert_eq!(
            english("id de trabajo no válido: --x"),
            "invalid job id: --x"
        );
        assert_eq!(
            english("el trabajo ab12cd34 sigue en marcha tras claude stop"),
            "job ab12cd34 is still running after claude stop"
        );
        // Lo de dentro también se traduce.
        assert_eq!(
            english(
                "no se pudo parar el trabajo en segundo plano ab12cd34 de Claude Code (no \
                 encuentro claude): sigue en marcha, y su conversación no se retomará mientras siga"
            ),
            "could not stop Claude Code's background job ab12cd34 (claude not found): it is still \
             running, and its conversation will not be resumed while it is"
        );
        assert_eq!(
            english(
                "su conversación sigue en el trabajo en segundo plano ab12cd34 de Claude Code, que \
                 no se pudo parar: claude stop ab12cd34: no existe"
            ),
            "its conversation is still in Claude Code's background job ab12cd34, which could not \
             be stopped: claude stop ab12cd34: no existe"
        );
    }

    #[test]
    fn reorders() {
        assert_eq!(english("no existe /tmp/a b"), "/tmp/a b does not exist");
        assert_eq!(
            english("«rel/x» no es una ruta completa"),
            "“rel/x” is not a full path"
        );
        assert_eq!(
            english("el otro equipo usa otro hub (https://a); este usa wss://b"),
            "the other machine uses a different hub (https://a); this one uses wss://b"
        );
    }

    #[test]
    fn most_specific_wins() {
        assert_eq!(
            english("no existe la carpeta /w"),
            "folder /w does not exist"
        );
        assert_eq!(
            english("no se pudo guardar: disco lleno"),
            "could not save: disco lleno"
        );
        assert_eq!(
            english("no se pudo guardar el código: e"),
            "could not save the code: e"
        );
        assert_eq!(
            english("no se pudo guardar la sesión: e"),
            "could not save the session: e"
        );
        assert_eq!(
            english("no se pudo guardar la sesión renovada: e"),
            "could not save the renewed session: e"
        );
        assert_eq!(
            english("Tarea en segundo plano: aviso"),
            "Background task: notice"
        );
        assert_eq!(
            english("Tarea en segundo plano: failed"),
            "Background task: failed"
        );
    }

    #[test]
    fn mode_and_model_messages() {
        assert_eq!(
            english("no se llega al modo plan con shift+tab"),
            "shift+tab does not reach mode plan"
        );
        assert_eq!(
            english("en el menú de /model no está «Gemini»"),
            "“Gemini” is not in the /model menu"
        );
        assert_eq!(english("modo desconocido: «x»"), "unknown mode: “x”");
        assert_eq!(
            english("Claude no tiene mensajes en cola"),
            "Claude has no queued messages"
        );
    }

    #[test]
    fn nested_messages_too() {
        assert_eq!(
            english("no se pudo renovar la sesión: respuesta que no se entiende"),
            "could not renew the session: unintelligible response"
        );
        assert_eq!(
            english("no se pudo cambiar la cuenta de Claude: Claude tiene ocupado /h/.claude"),
            "could not switch Claude's account: Claude is holding /h/.claude"
        );
    }

    /// Los errores del plan, también los que tienen un hueco que puede ir vacío.
    #[test]
    fn plan_messages() {
        assert_eq!(
            english("no hay ninguna tarea \"t7\"; las que hay: t1, t2, …"),
            "task \"t7\" not found; ids: t1, t2, …"
        );
        assert_eq!(
            english("no hay ninguna tarea \"t7\"; las que hay: "),
            "task \"t7\" not found; the plan has no tasks"
        );
        assert_eq!(
            english("id no válido \"\": de 1 a 64 letras, dígitos, '.', '_' o '-'"),
            "invalid id \"\": 1 to 64 letters, digits, '.', '_' or '-'"
        );
        assert_eq!(
            english("id no válido \"f 1\": de 1 a 64 letras, dígitos, '.', '_' o '-'"),
            "invalid id \"f 1\": 1 to 64 letters, digits, '.', '_' or '-'"
        );
        assert_eq!(
            english("demasiadas tareas (501): como mucho 500"),
            "too many tasks (501): at most 500"
        );
        assert_eq!(
            english(
                "estado desconocido \"hecho\": vale pending, in_progress, done, skipped, blocked o failed"
            ),
            "unknown status \"hecho\": use pending, in_progress, done, skipped, blocked or failed"
        );
        assert_eq!(
            english(
                "estado desconocido \"\": vale pending, in_progress, done, skipped, blocked o failed"
            ),
            "unknown status \"\": use pending, in_progress, done, skipped, blocked or failed"
        );
        assert_eq!(
            english("esta sesión no tiene plan"),
            "this session has no plan"
        );
        assert_eq!(
            english("no se pudo leer el plan: Is a directory (os error 21)"),
            "could not read the plan: Is a directory (os error 21)"
        );
        assert_eq!(
            english("la sesión ya no existe"),
            "the session no longer exists"
        );
    }

    /// Los de las herramientas del tablero: los errores y las etiquetas de `board`.
    #[test]
    fn board_tool_messages() {
        assert_eq!(
            english("no hay ningún objetivo «Docs» en «Web»; los que hay: «A», «B»"),
            "there is no objective “Docs” in “Web”; these are: «A», «B»"
        );
        assert_eq!(
            english("hay 2 proyectos «web»: «Web» aa, «web» bb; usa el id"),
            "there are 2 projects “web”: «Web» aa, «web» bb; use the id"
        );
        assert_eq!(
            english("el objeto ee no se puede leer (sin su clave): no se cambia ni se borra"),
            "object ee can't be read (without its key): it is neither changed nor deleted"
        );
        assert_eq!(
            english(
                "demasiadas escrituras en el tablero: prueba en un rato (el borrado se quedó a \
                 medias: vuelve a pedirlo para acabar)"
            ),
            "too many writes to the board: try again in a while (the deletion was left halfway: \
             ask again to finish it)"
        );
        assert_eq!(
            english("el tablero no está disponible: el nido no tiene cuenta"),
            "the board is not available: this nido has no account"
        );
        // Las etiquetas de `board` no están aquí: un nombre que acabe como una no cambia.
        assert_eq!(
            english("no hay ningún objetivo «Pruebas fallidas»"),
            "there is no objective “Pruebas fallidas”"
        );
    }

    /// Los de los navegadores (los lee el modelo, en inglés).
    #[test]
    fn browser_messages() {
        assert_eq!(
            english("el navegador a1b2 no está conectado"),
            "the browser a1b2 is not connected"
        );
        assert_eq!(
            english("el navegador Casa (a1b2) no está conectado"),
            "the browser Casa (a1b2) is not connected"
        );
        assert_eq!(
            english(
                "hay varios navegadores conectados (a1 «casa» (mac), b2 «trabajo» (wsl)): elige \
                 uno con select_browser"
            ),
            "several browsers are connected (a1 «casa» (mac), b2 «trabajo» (wsl)): choose one \
             with select_browser"
        );
        assert_eq!(english("llamada cancelada"), "call cancelled");
    }

    /// Los de la memoria de la voz.
    #[test]
    fn voice_memory_messages() {
        assert_eq!(english("la nota está vacía"), "the note is empty");
        assert_eq!(
            english("hay 50 notas: olvida alguna"),
            "there are 50 notes: forget one"
        );
        assert_eq!(
            english("id de llamada no válido: de 1 a 64 caracteres entre A-Z, a-z, 0-9, '_' y '-'"),
            "invalid call id: 1 to 64 characters from A-Z, a-z, 0-9, '_' and '-'"
        );
        assert_eq!(
            english("no se pudo leer la memoria: Is a directory (os error 21)"),
            "could not read the memory: Is a directory (os error 21)"
        );
        assert_eq!(
            english(
                "no se pudo leer la memoria: no se entiende (EOF while parsing an object at line 1 \
                 column 6) y no se pudo apartar como voice-memory.json.bad: Is a directory (os \
                 error 21)"
            ),
            "could not read the memory: it can't be understood (EOF while parsing an object at \
             line 1 column 6) and could not be set aside as voice-memory.json.bad: Is a directory \
             (os error 21)"
        );
        assert_eq!(
            english("no se pudo guardar la memoria: disco lleno"),
            "could not save the memory: disco lleno"
        );
        assert_eq!(
            english("solo un teléfono o una web emparejados pueden usar la memoria de la voz"),
            "only a paired phone or browser can use the voice memory"
        );
        assert_eq!(english("no hay esa nota"), "no such note");
        assert_eq!(
            english("kind tiene que ser «resumen» o «bitácora»"),
            "kind must be “resumen” or “bitácora”"
        );
    }

    /// Los de contestar en nombre del usuario (el agente de voz).
    #[test]
    fn answer_refusals() {
        assert_eq!(
            english("Claude está esperando una respuesta en un menú: contéstala primero"),
            "Claude is waiting for an answer in a menu: answer it first"
        );
        assert_eq!(
            english("en pantalla ya no está lo que se confirmó"),
            "what was confirmed is no longer on screen"
        );
        assert_eq!(
            english("el mensaje solo tiene caracteres de control"),
            "the message only has control characters"
        );
        assert_eq!(
            english("eligió la opción, pero Claude espera en otro menú: no se mandó el texto"),
            "the option was chosen, but Claude is waiting in another menu: the text was not sent"
        );
    }

    /// Los de la sesión privilegiada (los lee el modelo, en inglés).
    #[test]
    fn privileged_session_messages() {
        assert_eq!(
            english("solo una sesión privilegiada puede usar «keys»"),
            "only a privileged session can use “keys”"
        );
        assert_eq!(
            english("no puedes hacerlo sobre ti misma"),
            "you cannot do that to yourself"
        );
        assert_eq!(
            english("una sesión privilegiada no puede actuar sobre otra privilegiada"),
            "a privileged session cannot act on another privileged session"
        );
        assert_eq!(
            english(crate::prompt::TRUST_KEYS),
            "the screen asks whether to trust the folder: only the user answers that"
        );
        assert_eq!(english("faltan las teclas"), "the keys are missing");
        assert_eq!(
            english("más de 64 pasos de teclas"),
            "more than 64 key steps"
        );
        assert_eq!(english("tecla desconocida: «F13»"), "unknown key: “F13”");
        assert_eq!(
            english("un trozo de texto vacío o solo con caracteres de control"),
            "a piece of text that is empty or only has control characters"
        );
        assert_eq!(
            english("cada paso lleva key o text, uno de los dos"),
            "each step has key or text, exactly one of them"
        );
        assert_eq!(
            english("el texto pasa de 4 KB"),
            "the text is longer than 4 KB"
        );
        assert_eq!(
            english("solo una sesión de Claude puede ser privilegiada"),
            "only a Claude session can be privileged"
        );
        assert_eq!(
            english("la sesión de consultas de la voz no puede ser privilegiada"),
            "the voice's queries session cannot be privileged"
        );
        assert_eq!(
            english("una sesión de utebo/ia no puede ser privilegiada"),
            "a utebo/ia session cannot be privileged"
        );
        assert_eq!(
            english(crate::server::PRIVILEGE_WORKING),
            "it is working: restarting it would cut its turn short"
        );
        assert_eq!(
            english("esa sesión es privilegiada: solo el usuario puede actuar sobre ella"),
            "that session is privileged: only the user can act on it"
        );
        assert_eq!(
            english("solo sobre sesiones de Claude"),
            "only on Claude sessions"
        );
        assert_eq!(
            english(
                "«type» no vale en una sesión de utebo/ia: su Claude lleva la clave de utebo/ia \
                 en el entorno"
            ),
            "“type” does not work on a utebo/ia session: its Claude has the utebo/ia key in its \
             environment"
        );
        assert_eq!(
            english(
                "«keys» solo vale en una sesión que es Claude directamente, sin una shell detrás"
            ),
            "“keys” only works on a session that runs Claude itself, not a shell"
        );
        assert_eq!(
            english("solo sobre sesiones de Claude (la sesión se ha quedado parada)"),
            "only on Claude sessions (the session has been left stopped)"
        );
        assert_eq!(
            english(crate::prompt::NOT_READY),
            "Claude is not ready yet: neither its input box nor a menu is on screen"
        );
        assert_eq!(
            english(crate::server::PRIVILEGE_ONLY_USER),
            "only the user can change the privileged mark, from outside a nido session: the web, \
             the app or a terminal that is not nido's"
        );
        assert_eq!(
            english(crate::server::PRIVILEGE_STARTED),
            "the session has just started: try again"
        );
        assert_eq!(
            english(crate::mcp_api::TRUST_QUOTED),
            "the screen seems to ask whether to trust the folder (it may be quoted text): while \
             it shows, neither `type` nor `keys`"
        );
        assert_eq!(
            english(
                "la sesión no llegó a arrancar (la marca ya está cambiada: arrancará con ella)"
            ),
            "the session did not come up (the mark is already changed: it will start with it)"
        );
    }

    #[test]
    fn a_hole_is_never_empty() {
        assert_eq!(english("no existe "), "no existe ");
        assert_eq!(
            english("el hub no aceptó la firma ()"),
            "the hub did not accept the signature"
        );
        assert_eq!(
            english("el hub no aceptó la firma (x)"),
            "the hub did not accept the signature (x)"
        );
    }

    #[test]
    fn no_match() {
        assert_eq!(
            english("algo que nadie ha escrito"),
            "algo que nadie ha escrito"
        );
        assert_eq!(english(""), "");
        assert_eq!(
            english("No such file or directory (os error 2)"),
            "No such file or directory (os error 2)"
        );
    }

    #[tokio::test]
    async fn follows_the_request() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        assert_eq!(tr("cuenta no válida"), "invalid account");
        assert_eq!(
            scope(Lang::Es, async { tr("cuenta no válida") }).await,
            "cuenta no válida"
        );
        assert_eq!(
            scope(Lang::En, async { tr("cuenta no válida") }).await,
            "invalid account"
        );
    }

    #[test]
    fn accept_language() {
        assert_eq!(parse_accept_language("es-ES,es;q=0.9"), Lang::Es);
        assert_eq!(parse_accept_language("es"), Lang::Es);
        assert_eq!(parse_accept_language("ES-mx"), Lang::Es);
        assert_eq!(parse_accept_language("en-US"), Lang::En);
        assert_eq!(parse_accept_language("en-US,en;q=0.9,es;q=0.8"), Lang::En);
        assert_eq!(parse_accept_language("en;q=0.5, es"), Lang::Es);
        assert_eq!(parse_accept_language("fr"), Lang::En);
        assert_eq!(parse_accept_language(""), Lang::En);
        assert_eq!(parse_accept_language("*"), Lang::En);
        assert_eq!(parse_accept_language("es;q=0"), Lang::En);
        assert_eq!(parse_accept_language("estonian"), Lang::En);
    }

    /// Cada `{}` del patrón tiene su `{n}` en la plantilla (de 0 a n-1, cada uno al menos una
    /// vez), sin huecos seguidos ni patrones sin texto fijo, y sin patrones repetidos.
    #[test]
    fn the_terminal_language_comes_from_the_locale() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            lang_of_env(move |k| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_owned())
            })
        };
        assert_eq!(env(&[("LANG", "es_ES.UTF-8")]), Lang::Es);
        assert_eq!(env(&[("LANG", "es")]), Lang::Es);
        assert_eq!(env(&[("LANG", "C.UTF-8")]), Lang::En);
        assert_eq!(env(&[("LANG", "en_US.UTF-8")]), Lang::En);
        assert_eq!(env(&[]), Lang::En);
        // LC_ALL manda; uno vacío no cuenta.
        assert_eq!(env(&[("LC_ALL", "en_GB"), ("LANG", "es_ES")]), Lang::En);
        assert_eq!(env(&[("LC_ALL", ""), ("LANG", "es_ES")]), Lang::Es);
        assert_eq!(
            env(&[("LC_MESSAGES", "es_MX.UTF-8"), ("LANG", "C")]),
            Lang::Es
        );
        assert_eq!(
            in_lang(Lang::En, "el texto está vacío"),
            "the text is empty"
        );
        assert_eq!(
            in_lang(Lang::Es, "el texto está vacío"),
            "el texto está vacío"
        );
    }

    /// Lo que se dice cuando una sesión no arranca, entero (con lo de dentro también traducido).
    #[test]
    fn launch_failures() {
        assert_eq!(
            english("la sesión no arrancó: ya hay un guardián en /run/nido/ab12.sock"),
            "the session did not start: there is already a session holder at /run/nido/ab12.sock"
        );
        assert_eq!(
            english("la sesión no arrancó: registro: expected value at line 1 column 1"),
            "the session did not start: registry: expected value at line 1 column 1"
        );
        assert_eq!(
            english("la sesión no arrancó: el programa terminó con el código 0xC0000005"),
            "the session did not start: the program exited with code 0xC0000005"
        );
        assert_eq!(
            english("la sesión no arrancó: el programa terminó"),
            "the session did not start: the program exited"
        );
        assert_eq!(
            english(
                "la sesión no arrancó: no se pudo abrir el historial /h/s/history.ans: \
                 Permission denied (os error 13)"
            ),
            "the session did not start: could not open the history /h/s/history.ans: Permission \
             denied (os error 13)"
        );
        assert_eq!(
            english("la sesión no arrancó: no hay ninguna sesión ab12"),
            "the session did not start: there is no session ab12"
        );
        assert_eq!(
            english("no se pudo parar: su guardián sigue en marcha"),
            "could not stop it: its session holder is still running"
        );
        assert_eq!(
            english("la sesión no llegó a arrancar"),
            "the session did not get to start"
        );
        assert_eq!(
            english("no se pudo arrancar: systemd-run: Failed to start transient service"),
            "could not start: systemd-run: Failed to start transient service"
        );
    }

    /// Lo de utebo/ia, entero (también dentro de por qué no arrancó una sesión).
    #[test]
    fn utebo() {
        assert_eq!(
            english(&format!(
                "la sesión no arrancó: {}",
                crate::utebo::MISSING_KEY
            )),
            "the session did not start: the utebo/ia key is missing: set it in the accounts panel"
        );
        assert_eq!(
            english(crate::utebo::BAD_KEY),
            "the utebo/ia key is not valid"
        );
        assert_eq!(
            english(crate::utebo::BAD_FORMAT),
            "the utebo/ia key must start with sk-utebo-"
        );
        assert_eq!(
            english(crate::utebo::BAD_MODEL),
            "utebo/ia has no such model"
        );
        assert_eq!(
            english("no se pudo comprobar la clave de utebo/ia: utebo/ia contestó HTTP 500"),
            "could not check the utebo/ia key: utebo/ia answered HTTP 500"
        );
        assert_eq!(
            english("no se pudo comprobar la clave de utebo/ia: no se pudo conectar con utebo/ia"),
            "could not check the utebo/ia key: could not connect to utebo/ia"
        );
        assert_eq!(
            english("proveedor desconocido: «x»"),
            "unknown provider: «x»"
        );
        assert_eq!(
            english(crate::utebo::NO_CLAUDE),
            "a utebo/ia session must be a Claude one"
        );
        assert_eq!(
            english(crate::utebo::NO_EXE),
            "the nido executable cannot be found"
        );
        assert_eq!(
            english(crate::utebo::CHANGED_MEANWHILE),
            "the utebo/ia key has just changed from another machine: check it again"
        );
        assert_eq!(
            english(&crate::utebo::running_notice(true, 2)),
            "the running utebo/ia sessions (2) keep the previous key until they restart"
        );
        assert_eq!(
            english(&crate::utebo::running_notice(false, 1)),
            "the running utebo/ia sessions (1) keep the key until they restart"
        );
        assert_eq!(
            english("«glm» es un modelo de utebo/ia: open abre sesiones de Claude"),
            "«glm» is a utebo/ia model: open opens Claude sessions"
        );
    }

    #[test]
    fn browser_secret_messages() {
        assert_eq!(
            english("el usuario no aprobó «gh» para https://login.example.com"),
            "the user did not approve «gh» for https://login.example.com"
        );
        assert_eq!(
            english("nombre de secreto no válido: \"A b\" (a-z, 0-9, «_» o «-»; hasta 64)"),
            "invalid secret name: \"A b\" (a-z, 0-9, «_» or «-»; up to 64)"
        );
        assert_eq!(
            english("«secret_target» no se puede llamar desde una sesión"),
            "«secret_target» cannot be called from a session"
        );
        assert_eq!(
            english("este dispositivo es demasiado nuevo para aprobar"),
            "this device is too new to approve"
        );
        assert_eq!(
            english("no se pudo guardar el secreto: el secreto ya existe"),
            "could not save the secret: the secret already exists"
        );
    }

    #[test]
    fn table_is_consistent() {
        let mut seen = std::collections::HashSet::new();
        for (pattern, template) in TABLE {
            assert!(seen.insert(*pattern), "patrón repetido: {pattern}");
            let holes = pattern.matches("{}").count();
            assert!(!pattern.contains("{}{}"), "huecos seguidos: {pattern}");
            assert!(
                !pattern.replace("{}", "").is_empty(),
                "sin texto fijo: {pattern}"
            );
            let mut used = std::collections::BTreeSet::new();
            let mut rest = *template;
            while let Some(i) = rest.find('{') {
                let after = &rest[i + 1..];
                let end = after
                    .find('}')
                    .unwrap_or_else(|| panic!("«{{» suelto: {template}"));
                let n: usize = after[..end]
                    .parse()
                    .unwrap_or_else(|_| panic!("hueco sin número: {template}"));
                used.insert(n);
                rest = &after[end + 1..];
            }
            let want: std::collections::BTreeSet<usize> = (0..holes).collect();
            assert_eq!(used, want, "{pattern} → {template}");
            assert!(!template.contains("{}"), "plantilla con «{{}}»: {template}");
        }
    }
}
