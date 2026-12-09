//! Las preguntas de Claude Code con varias pestañas y de varias respuestas como las pinta la
//! versión de ahora (pestañas sin ☐/☒ con la activa en inverso, `[ ]` en las opciones, «Type
//! something else», «Space to toggle»): reconocerlas y contestarlas. Con un Claude de mentira
//! propio que las pinta así y atiende las teclas.

use super::*;
use std::sync::{Arc, Mutex};

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/pantallas/{name}.txt", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).unwrap()
}

fn tabs(m: &Menu) -> Vec<(&str, bool, bool)> {
    m.tabs
        .iter()
        .map(|t| (t.label.as_str(), t.done, t.active))
        .collect()
}

const EVENTOS: &str = "¿De qué debe avisar nido a la sesión suscrita? Llegará por su canal como un \
    aviso de nido, no de la otra sesión.";

/// La pantalla de la captura: la primera de dos preguntas, de varias respuestas.
#[test]
fn new_tabs_multi_select() {
    let m = parse(&fixture("pregunta_pestanas")).unwrap();
    assert_eq!(m.kind, Kind::Question);
    assert_eq!(
        m.title.as_deref(),
        Some(
            EVENTOS
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .as_str()
        )
    );
    // «Ask» es el rótulo de delante, no una pestaña; «Submit», el envío final.
    assert_eq!(
        tabs(&m),
        [("Eventos", false, true), ("Duración", false, false)]
    );
    assert!(m.multi);
    assert_eq!(
        m.options
            .iter()
            .map(|o| o.label.as_str())
            .collect::<Vec<_>>(),
        [
            "Terminó su turno",
            "Tiene una pregunta",
            "Arranca o se para",
            "Se para por el límite",
            "Type something else"
        ]
    );
    assert!(m.options.iter().all(|o| o.checked == Some(false)));
    assert!(m.options[4].input && !m.options[3].input);
    assert_eq!(
        m.options[0].detail.as_deref(),
        Some(
            "Pasa de trabajando a parada esperando: ha acabado lo que tenía en marcha. Lleva un \
             resumen corto de lo último que dijo."
        )
    );
    assert_eq!(m.options[4].detail, None, "«Next» no es su descripción");
    assert_eq!(m.nav_row(), Some(5));
    assert_eq!(m.selected_row(), Some(0));
    assert_eq!(
        m.hint.as_deref(),
        Some("↑/↓ to navigate · ←/→ to switch · Space to toggle · Esc to cancel")
    );
    assert!(m.shows_question(EVENTOS));
    assert!(m.space_toggles());
}

/// La activa también con un color de fondo (en vez de inverso), y las ya contestadas con su
/// marca (delante o detrás); la que tiene espacios en el nombre, entera.
#[test]
fn new_tabs_background_and_done() {
    let text = fixture("pregunta_pestanas").replace(
        "  Ask  \x1b[7m Eventos \x1b[m  Duración   Submit",
        "  Ask  ✓ Mi tema   Otra ✔  \x1b[38;2;0;0;0;48;2;177;185;249m Eventos \x1b[m  Duración   Submit",
    );
    let m = parse(&text).unwrap();
    assert_eq!(
        tabs(&m),
        [
            ("Mi tema", true, false),
            ("Otra", true, false),
            ("Eventos", false, true),
            ("Duración", false, false)
        ]
    );
}

/// En la de antes, la activa es la del color de fondo.
#[test]
fn old_tabs_active() {
    let m = parse(&fixture("pregunta_varias")).unwrap();
    assert_eq!(tabs(&m), [("Color", false, true), ("Frutas", false, false)]);
    assert!(!m.space_toggles());
}

/// Una marcada, en cualquiera de sus formas.
#[test]
fn new_checked_marks() {
    for mark in ["x", "X", "✔", "✓", "×", "■"] {
        let text =
            fixture("pregunta_pestanas").replace("2. [ ] Tiene", &format!("2. [{mark}] Tiene"));
        let m = parse(&text).unwrap();
        assert_eq!(m.options[1].checked, Some(true), "{mark}");
        assert_eq!(m.options[1].label, "Tiene una pregunta");
    }
}

/// Con la pestaña «Submit» activa (el envío final), aunque no diga «Submit answers».
#[test]
fn submit_tab_is_the_review() {
    let text = [
        "────────────────────────────────────────",
        "  Ask   ✓ Eventos    ✓ Duración  \x1b[7m Submit \x1b[m",
        "",
        "  Ready to submit your answers?",
        "",
        "  ❯ 1. Submit",
        "    2. Cancel",
        "",
        "  Enter to select · ←/→ to switch · Esc to cancel",
    ]
    .join("\n");
    let m = parse(&text).unwrap();
    assert_eq!(m.kind, Kind::Review);
    assert_eq!(m.submit_option(), Some(0));
}

/// Una sola pregunta de una respuesta sin línea de pestañas ni «Chat about this»: es una
/// pregunta por su «Type something else».
#[test]
fn single_without_tabs_is_a_question() {
    let text = [
        "────────────────────────────────────────",
        "  │ ¿Cuánto dura una suscripción?",
        "  ❯ 1. Siempre de un solo aviso",
        "    2. Siempre hasta darse de baja",
        "    3. Type something else",
        "",
        "  Enter to select · ↑/↓ to navigate · Esc to cancel",
    ]
    .join("\n");
    let m = parse(&text).unwrap();
    assert_eq!(m.kind, Kind::Question);
    assert!(!m.multi && m.options[2].input);
}

// ---------- Contestarlas, con un Claude de mentira que las pinta así ----------

struct Q {
    header: &'static str,
    question: &'static str,
    multi: bool,
    options: Vec<(&'static str, &'static str)>,
}

/// Lo que pinta y hace Claude Code con AskUserQuestion (lo que no se sabe de la versión de
/// verdad va en interruptores, y nido tiene que funcionar con cualquiera).
struct Ask {
    qs: Vec<Q>,
    /// La pestaña activa; `qs.len()` es «Submit».
    tab: usize,
    /// La fila del cursor en la pestaña: las opciones, el campo de texto y, en las de varias,
    /// «Next».
    cursor: usize,
    checked: Vec<Vec<bool>>,
    text: Vec<String>,
    answered: Vec<Option<Vec<String>>>,
    /// Lo que se mandó al final (con «Submit»).
    submitted: Option<Vec<Vec<String>>>,
    cancelled: bool,
    /// Los números eligen (en las de una) o marcan (en las de varias); si no, no hacen nada.
    digits: bool,
    /// Enter sobre una opción de las de varias la marca (si no, no hace nada).
    enter_toggles: bool,
    /// Space no marca nada.
    deaf_space: bool,
    /// Escribir en el campo de texto de las de varias no lo marca.
    typing_unchecked: bool,
    /// La pestaña «Submit» es otra cosa (no un menú con «Submit answers»).
    odd_submit: bool,
    keys: Vec<Vec<u8>>,
}

impl Ask {
    fn new() -> Self {
        let qs = vec![
            Q {
                header: "Eventos",
                question: EVENTOS,
                multi: true,
                options: vec![
                    (
                        "Terminó su turno",
                        "Pasa de trabajando a parada esperando: ha acabado lo que tenía en marcha.",
                    ),
                    (
                        "Tiene una pregunta",
                        "Se queda esperando una respuesta, un permiso o la aprobación de un plan.",
                    ),
                    (
                        "Arranca o se para",
                        "La sesión se arranca, se para o se cae.",
                    ),
                    ("Se para por el límite", "Claude se queda sin uso."),
                ],
            },
            Q {
                header: "Duración",
                question: "¿Cuánto dura una suscripción?",
                multi: false,
                options: vec![
                    (
                        "A elección de quien se suscribe (Recomendado)",
                        "Por defecto, un solo aviso.",
                    ),
                    ("Siempre de un solo aviso", "Cada suscripción da un aviso."),
                    ("Siempre hasta darse de baja", "Avisa de todo lo elegido."),
                ],
            },
        ];
        let checked = qs
            .iter()
            .map(|q| vec![false; q.options.len() + 1])
            .collect();
        Self {
            text: vec![String::new(); qs.len()],
            answered: vec![None; qs.len()],
            qs,
            tab: 0,
            cursor: 0,
            checked,
            submitted: None,
            cancelled: false,
            digits: false,
            enter_toggles: false,
            deaf_space: false,
            typing_unchecked: false,
            odd_submit: false,
            keys: Vec::new(),
        }
    }

    fn rows(&self) -> usize {
        match self.qs.get(self.tab) {
            Some(q) => q.options.len() + 1 + usize::from(q.multi),
            None => 2,
        }
    }

    fn screen(&self) -> String {
        let mut out = vec!["● Hola.".to_owned(), String::new(), "─".repeat(80)];
        if self.submitted.is_some() || self.cancelled {
            out.push("❯ ".into());
            out.push("─".repeat(80));
            out.push("  ⏵⏵ auto mode on (shift+tab to cycle) · ? for shortcuts".into());
            return out.join("\n");
        }
        let mut tabs = "  Ask ".to_owned();
        let names = self
            .qs
            .iter()
            .enumerate()
            .map(|(i, q)| {
                if self.answered[i].is_some() {
                    format!("✓ {}", q.header)
                } else {
                    q.header.to_owned()
                }
            })
            .chain(["Submit".to_owned()]);
        for (i, name) in names.enumerate() {
            if i == self.tab {
                tabs.push_str(&format!("\x1b[7m {name} \x1b[m "));
            } else {
                tabs.push_str(&format!(" {name}  "));
            }
        }
        out.push(tabs.trim_end().to_owned());
        out.push(String::new());
        let cur = |row: usize| if row == self.cursor { "❯" } else { " " };
        let Some(q) = self.qs.get(self.tab) else {
            if self.odd_submit {
                out.push("  Eventos → Terminó su turno".into());
                out.push("  Duración → Not answered yet".into());
                out.push(String::new());
                out.push("  Enter to submit · Esc to cancel".into());
                return out.join("\n");
            }
            out.push("  Ready to submit your answers?".into());
            out.push(String::new());
            out.push(format!("  {} 1. Submit answers", cur(0)));
            out.push(format!("  {} 2. Cancel", cur(1)));
            out.push(String::new());
            out.push("  Enter to select · ↑/↓ to navigate · ←/→ to switch · Esc to cancel".into());
            return out.join("\n");
        };
        out.push(format!("  │ {}", q.question));
        let n = q.options.len();
        let boxed = |row: usize| {
            if !q.multi {
                String::new()
            } else if self.checked[self.tab][row] {
                "[✔] ".into()
            } else {
                "[ ] ".into()
            }
        };
        for (row, (label, desc)) in q.options.iter().enumerate() {
            let head = format!("  {} {}. {}", cur(row), row + 1, boxed(row));
            let col = head.chars().count();
            out.push(format!("{head}{label}"));
            out.push(format!("{}{desc}", " ".repeat(col)));
        }
        let text = &self.text[self.tab];
        let free = if text.is_empty() {
            "Type something else"
        } else {
            text
        };
        // Lo escrito, si es largo, sigue debajo (como en una pantalla estrecha).
        let head = format!("  {} {}. {}", cur(n), n + 1, boxed(n));
        let col = head.chars().count();
        match free.char_indices().rfind(|(i, c)| *c == ' ' && *i <= 24) {
            Some((at, _)) if free.chars().count() > 30 => {
                out.push(format!("{head}{}", &free[..at]));
                out.push(format!("{}{}", " ".repeat(col), &free[at + 1..]));
            }
            _ => out.push(format!("{head}{free}")),
        }
        if q.multi {
            out.push(format!("  {}    Next", cur(n + 1)));
        }
        out.push(String::new());
        out.push(if q.multi {
            "  ↑/↓ to navigate · ←/→ to switch · Space to toggle · Esc to cancel".into()
        } else {
            "  Enter to select · ↑/↓ to navigate · ←/→ to switch · Esc to cancel".into()
        });
        out.join("\n")
    }

    fn advance(&mut self) {
        let q = &self.qs[self.tab];
        let n = q.options.len();
        let text = self.text[self.tab].trim().to_owned();
        let mut chosen: Vec<String> = q
            .options
            .iter()
            .enumerate()
            .filter(|(i, _)| self.checked[self.tab][*i])
            .map(|(_, (l, _))| (*l).to_owned())
            .collect();
        if self.checked[self.tab][n] && !text.is_empty() {
            chosen.push(text);
        }
        self.answered[self.tab] = Some(chosen);
        self.tab += 1;
        self.cursor = 0;
    }

    fn pick_single(&mut self, row: usize) {
        let n = self.qs[self.tab].options.len();
        if row < n {
            self.answered[self.tab] = Some(vec![self.qs[self.tab].options[row].0.to_owned()]);
        } else if !self.text[self.tab].trim().is_empty() {
            self.answered[self.tab] = Some(vec![self.text[self.tab].trim().to_owned()]);
        } else {
            return;
        }
        self.tab += 1;
        self.cursor = 0;
    }

    fn submit(&mut self) {
        self.submitted = Some(
            self.answered
                .iter()
                .map(|a| a.clone().unwrap_or_default())
                .collect(),
        );
    }

    fn key(&mut self, k: &[u8]) {
        self.keys.push(k.to_vec());
        if self.submitted.is_some() || self.cancelled {
            return;
        }
        let rows = self.rows();
        match k {
            b"\x1b[A" => self.cursor = self.cursor.saturating_sub(1),
            b"\x1b[B" => self.cursor = (self.cursor + 1).min(rows - 1),
            b"\x1b[C" => {
                if self.tab < self.qs.len() {
                    self.tab += 1;
                    self.cursor = 0;
                }
            }
            b"\x1b[D" => {
                if self.tab > 0 {
                    self.tab -= 1;
                    self.cursor = 0;
                }
            }
            b"\r" => {
                let Some(q) = self.qs.get(self.tab) else {
                    match self.cursor {
                        0 => self.submit(),
                        _ => self.cancelled = true,
                    }
                    return;
                };
                let n = q.options.len();
                if !q.multi {
                    self.pick_single(self.cursor);
                } else if self.cursor == n + 1 {
                    self.advance();
                } else if self.enter_toggles && self.cursor < n {
                    let c = &mut self.checked[self.tab][self.cursor];
                    *c = !*c;
                }
            }
            b"\x7f" => {
                if self
                    .qs
                    .get(self.tab)
                    .is_some_and(|q| self.cursor == q.options.len())
                {
                    self.text[self.tab].pop();
                }
            }
            _ => {
                let s = String::from_utf8_lossy(k).into_owned();
                for c in s.chars() {
                    self.char(c);
                }
            }
        }
    }

    fn char(&mut self, c: char) {
        let Some(q) = self.qs.get(self.tab) else {
            if self.digits && c == '1' {
                self.submit();
            }
            return;
        };
        let n = q.options.len();
        let multi = q.multi;
        if self.cursor == n && !c.is_control() {
            // En el campo de texto, lo que se teclea (y en las de varias, lo marca).
            self.text[self.tab].push(c);
            if multi && !self.typing_unchecked {
                self.checked[self.tab][n] = true;
            }
            return;
        }
        if c == ' ' && multi && self.cursor < n {
            if self.deaf_space {
                return;
            }
            let x = &mut self.checked[self.tab][self.cursor];
            *x = !*x;
            return;
        }
        if let Some(d) = c.to_digit(10).filter(|_| self.digits) {
            let row = d as usize - 1;
            if row > n {
                return;
            }
            if multi {
                if row < n {
                    let x = &mut self.checked[self.tab][row];
                    *x = !*x;
                } else {
                    self.cursor = row;
                }
            } else if row < n {
                self.pick_single(row);
            } else {
                self.cursor = row;
            }
        }
    }
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, claude: Arc<Mutex<Ask>>) {
    while let Ok(Some(f)) = proto::read_frame(&mut s).await {
        match f {
            Frame::HistoryRequest(_) => {
                let text = claude.lock().unwrap().screen();
                if proto::write_frame(&mut s, &Frame::History(text.into_bytes()))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Frame::Input(k) => claude.lock().unwrap().key(&k),
            _ => {}
        }
    }
}

fn screen_of(
    claude: &Arc<Mutex<Ask>>,
) -> Screen<
    tokio::io::ReadHalf<tokio::io::DuplexStream>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
> {
    let (a, b) = tokio::io::duplex(1 << 16);
    tokio::spawn(serve(b, claude.clone()));
    let (rd, wr) = tokio::io::split(a);
    Screen::new(rd, wr)
}

fn eventos(choose: &[&str], text: Option<&str>) -> QuestionAnswer {
    QuestionAnswer {
        question: EVENTOS.into(),
        choose: choose.iter().map(|s| (*s).to_owned()).collect(),
        text: text.map(str::to_owned),
    }
}

fn duracion(choose: &str) -> QuestionAnswer {
    QuestionAnswer {
        question: "¿Cuánto dura una suscripción?".into(),
        choose: vec![choose.into()],
        text: None,
    }
}

fn request(questions: Vec<QuestionAnswer>) -> Request {
    Request {
        questions,
        expect: Some(Expect {
            kind: "question".into(),
            context: None,
        }),
        ..Default::default()
    }
}

fn want_sent() -> Vec<Vec<String>> {
    vec![
        vec![
            "Terminó su turno".into(),
            "Arranca o se para".into(),
            "termina un subagente".into(),
        ],
        vec!["Siempre de un solo aviso".into()],
    ]
}

/// Las dos pestañas de una vez: marcar varias (Space), escribir en «Type something else», «Next»,
/// elegir en la segunda y mandarlo todo al final («Submit answers»). Los números de Claude
/// pueden hacer algo o nada: nido no depende de ellos.
#[tokio::test(start_paused = true)]
async fn answers_all_tabs_at_once() {
    for digits in [false, true] {
        let c = Arc::new(Mutex::new(Ask::new()));
        c.lock().unwrap().digits = digits;
        let mut scr = screen_of(&c);
        let req = request(vec![
            eventos(
                &["Terminó su turno", "Arranca o se para"],
                Some("termina un subagente"),
            ),
            duracion("Siempre de un solo aviso"),
        ]);
        assert_eq!(answer(&mut scr, &req).await, Ok(()), "digits={digits}");
        let c = c.lock().unwrap();
        assert_eq!(c.submitted, Some(want_sent()), "digits={digits}");
        // Ni un número: con la ayuda nueva, flechas, Space y Enter.
        assert!(
            c.keys
                .iter()
                .all(|k| !k.iter().all(u8::is_ascii_digit) || k.is_empty()),
            "{:?}",
            c.keys
        );
    }
}

/// Una pestaña por petición, como la app y la web (que solo ven la de la pantalla): la primera
/// pasa a la segunda; la segunda, la última, manda.
#[tokio::test(start_paused = true)]
async fn answers_one_tab_at_a_time() {
    let c = Arc::new(Mutex::new(Ask::new()));
    let mut scr = screen_of(&c);
    let first = request(vec![eventos(
        &["Terminó su turno", "Arranca o se para"],
        Some("termina un subagente"),
    )]);
    assert_eq!(answer(&mut scr, &first).await, Ok(()));
    {
        let c = c.lock().unwrap();
        assert_eq!(c.tab, 1);
        assert_eq!(c.submitted, None);
    }
    // Lo que ve entonces la app: la segunda activa y la primera contestada.
    let m = parse(&c.lock().unwrap().screen()).unwrap();
    assert_eq!(
        tabs(&m),
        [("Eventos", true, false), ("Duración", false, true)]
    );
    assert!(!m.multi);
    let second = request(vec![duracion("Siempre de un solo aviso")]);
    assert_eq!(answer(&mut scr, &second).await, Ok(()));
    assert_eq!(c.lock().unwrap().submitted, Some(want_sent()));
}

/// Desmarcar la que ya venía marcada, y sin texto.
#[tokio::test(start_paused = true)]
async fn unchecks_what_is_not_chosen() {
    let c = Arc::new(Mutex::new(Ask::new()));
    c.lock().unwrap().checked[0][1] = true;
    let mut scr = screen_of(&c);
    let req = request(vec![
        eventos(&["Se para por el límite"], None),
        duracion("A elección de quien se suscribe (Recomendado)"),
    ]);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    assert_eq!(
        c.lock().unwrap().submitted,
        Some(vec![
            vec!["Se para por el límite".to_owned()],
            vec!["A elección de quien se suscribe (Recomendado)".to_owned()],
        ])
    );
}

/// Si una casilla no cambia (Claude no hace caso a Space), nido no sigue: ni «Next» ni enviar.
#[tokio::test(start_paused = true)]
async fn a_box_that_does_not_change_stops_it() {
    let c = Arc::new(Mutex::new(Ask::new()));
    c.lock().unwrap().deaf_space = true;
    let mut scr = screen_of(&c);
    let req = request(vec![
        eventos(&["Tiene una pregunta"], None),
        duracion("Siempre de un solo aviso"),
    ]);
    assert!(answer(&mut scr, &req).await.is_err());
    let c = c.lock().unwrap();
    assert_eq!((c.tab, c.submitted.clone()), (0, None));
    assert!(!c.keys.contains(&b"\r".to_vec()), "{:?}", c.keys);
}

/// Una opción que la pestaña no tiene: error sin teclear nada.
#[tokio::test(start_paused = true)]
async fn an_unknown_option_types_nothing() {
    let c = Arc::new(Mutex::new(Ask::new()));
    let mut scr = screen_of(&c);
    let r = answer(&mut scr, &request(vec![eventos(&["No existe"], None)])).await;
    assert!(r.is_err());
    assert!(c.lock().unwrap().keys.is_empty());
}

/// Solo texto en la de varias respuestas.
#[tokio::test(start_paused = true)]
async fn only_text_in_multi() {
    let c = Arc::new(Mutex::new(Ask::new()));
    let mut scr = screen_of(&c);
    let req = request(vec![
        eventos(&[], Some("solo esto")),
        duracion("Siempre hasta darse de baja"),
    ]);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    assert_eq!(
        c.lock().unwrap().submitted,
        Some(vec![
            vec!["solo esto".to_owned()],
            vec!["Siempre hasta darse de baja".to_owned()],
        ])
    );
}

/// Lo que reciben la web y la app: cada pestaña con `active` (además de `label` y `done`).
#[test]
fn tabs_in_json() {
    let m = parse(&fixture("pregunta_pestanas")).unwrap();
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(v["kind"], "question");
    assert_eq!(v["multi"], true);
    assert_eq!(
        v["tabs"],
        serde_json::json!([
            {"label": "Eventos", "done": false, "active": true},
            {"label": "Duración", "done": false, "active": false}
        ])
    );
    assert_eq!(v["options"][4]["input"], true);
}

/// Si lo escrito no queda marcado, Claude no lo mandaría: nido para sin «Next».
#[tokio::test(start_paused = true)]
async fn typed_text_left_unchecked_stops_it() {
    let c = Arc::new(Mutex::new(Ask::new()));
    c.lock().unwrap().typing_unchecked = true;
    let mut scr = screen_of(&c);
    let req = request(vec![eventos(&["Terminó su turno"], Some("algo más"))]);
    assert_eq!(
        answer(&mut scr, &req).await,
        Err("lo escrito no ha quedado marcado".into())
    );
    let c = c.lock().unwrap();
    assert_eq!((c.tab, c.text[0].as_str()), (0, "algo más"));
    assert!(!c.keys.contains(&b"\r".to_vec()), "{:?}", c.keys);
}

/// Un reintento con el texto ya escrito (y marcado) no lo escribe otra vez.
#[tokio::test(start_paused = true)]
async fn typed_text_is_not_typed_twice() {
    let c = Arc::new(Mutex::new(Ask::new()));
    {
        let mut c = c.lock().unwrap();
        c.text[0] = "termina un subagente".into();
        c.checked[0][4] = true;
    }
    let mut scr = screen_of(&c);
    let req = request(vec![
        eventos(
            &["Terminó su turno", "Arranca o se para"],
            Some("termina un subagente"),
        ),
        duracion("Siempre de un solo aviso"),
    ]);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    assert_eq!(c.lock().unwrap().submitted, Some(want_sent()));
}

/// Un texto propio largo, partido en dos líneas en la pantalla: se reconoce igual (también al
/// reintentar, ya escrito).
#[tokio::test(start_paused = true)]
async fn long_typed_text_split_in_two_lines() {
    const LONG: &str =
        "termina un subagente. de qué avisa lo puede elegir la sesión que se suscribe";
    let c = Arc::new(Mutex::new(Ask::new()));
    let mut scr = screen_of(&c);
    let req = request(vec![
        eventos(&["Terminó su turno"], Some(LONG)),
        duracion("Siempre de un solo aviso"),
    ]);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    assert_eq!(
        c.lock().unwrap().submitted,
        Some(vec![
            vec!["Terminó su turno".to_owned(), LONG.to_owned()],
            vec!["Siempre de un solo aviso".to_owned()],
        ])
    );
    // Lo que se ve con el texto ya escrito: sigue siendo el campo de texto, marcado.
    let mut a = Ask::new();
    a.text[0] = LONG.into();
    a.checked[0][4] = true;
    let m = parse(&a.screen()).unwrap();
    assert!(m.options[4].input, "{m:#?}");
    assert_eq!(m.options[4].checked, Some(true));
    assert!(m.options[4].detail.is_some());
    assert_eq!(m.nav_row(), Some(5));
}

/// Si tras la última pregunta Claude espera en «Submit» con algo que nido no reconoce, es un
/// error (las respuestas no se han mandado), no un «hecho».
#[tokio::test(start_paused = true)]
async fn an_unknown_submit_tab_is_an_error() {
    let c = Arc::new(Mutex::new(Ask::new()));
    c.lock().unwrap().odd_submit = true;
    let mut scr = screen_of(&c);
    let req = request(vec![
        eventos(&["Terminó su turno"], None),
        duracion("Siempre de un solo aviso"),
    ]);
    assert_eq!(answer(&mut scr, &req).await, Err(SUBMIT_UNKNOWN.into()));
    assert_eq!(c.lock().unwrap().submitted, None);
}

/// La pestaña activa, pasando por el emulador de la sesión como la pinta Claude (inverso con
/// `ESC[7m`, o con color de fondo): sigue saliendo así de la pantalla que ve nido.
#[test]
fn active_tab_through_the_emulator() {
    use crate::emu::Emu;
    use crate::history::History;
    for (on, off) in [
        ("\x1b[7m", "\x1b[27m"),
        ("\x1b[38;2;0;0;0;48;2;177;185;249m", "\x1b[39;49m"),
    ] {
        let mut emu = Emu::new(92, 30, History::in_memory(1 << 20));
        let text = fixture("pregunta_pestanas")
            .replace("\x1b[7m", on)
            .replace("\x1b[m", off)
            .replace('\n', "\r\n");
        emu.process(text.as_bytes());
        let m = parse(&emu.screen_text()).unwrap();
        assert_eq!(
            tabs(&m),
            [("Eventos", false, true), ("Duración", false, false)],
            "{on:?}"
        );
        assert_eq!(m.kind, Kind::Question);
        assert!(m.multi);
    }
}
