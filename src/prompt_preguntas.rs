//! Las preguntas de Claude Code con varias pestañas y de varias respuestas como las pinta la
//! versión de ahora (2.1.340: pestañas sin ☐/☒ con la activa en inverso y « ✔» detrás de las
//! contestadas, `[ ]`/`[✔]` en las opciones, «Type something else», «Space to toggle»):
//! reconocerlas y contestarlas. Las pantallas `pestanas_*` son de verdad, paso a paso: del 1 al 9,
//! una pregunta «Frutas» de varias respuestas y otra «Color» de una, con pestañas; del 10 al 19,
//! cada una suelta (con la cabecera «Ask · Color» en vez de pestañas). El Claude de mentira de
//! abajo las pinta igual y atiende las teclas como él.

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
    assert!(m.arrows());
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
    assert!(!m.arrows());
}

/// Una marcada, en cualquiera de sus formas; con otra cosa entre corchetes no es una casilla.
#[test]
fn new_checked_marks() {
    for mark in ["x", "X", "✔", "✓", "×", "■", "☒"] {
        let text =
            fixture("pregunta_pestanas").replace("2. [ ] Tiene", &format!("2. [{mark}] Tiene"));
        let m = parse(&text).unwrap();
        assert_eq!(m.options[1].checked, Some(true), "{mark}");
        assert_eq!(m.options[1].label, "Tiene una pregunta");
    }
    let text = fixture("pregunta_pestanas").replace("2. [ ] Tiene", "2. [A] Tiene");
    let m = parse(&text).unwrap();
    assert_eq!(m.options[1].checked, None);
    assert_eq!(m.options[1].label, "[A] Tiene una pregunta");
}

/// En una de una respuesta (sin «Next»/«Submit» ni ninguna `[ ]`), lo de entre corchetes es de
/// la etiqueta, también con una marca conocida.
#[test]
fn brackets_in_a_single_answer_are_labels() {
    for (a, b) in [("[A] Uno", "[B] Dos"), ("[x] Uno", "[✔] Dos")] {
        let text = [
            "────────────────────────────────────────",
            "  │ ¿Cuál?",
            &format!("  ❯ 1. {a}"),
            &format!("    2. {b}"),
            "    3. Type something else",
            "",
            "  Enter to select · ↑/↓ to navigate · Esc to cancel",
        ]
        .join("\n");
        let m = parse(&text).unwrap();
        assert_eq!(m.kind, Kind::Question);
        assert!(!m.multi, "{a}");
        assert_eq!(checks(&m), [None; 3]);
        assert_eq!(m.options[0].label, a);
        assert_eq!(m.options[1].label, b);
        assert!(m.options[2].input);
    }
}

/// Lo de encima de un permiso no son pestañas aunque lo parezca (una orden con «   Submit»,
/// incluso con «Ask» delante y algo resaltado); ni una línea así sin nada resaltado encima de
/// otro menú.
#[test]
fn a_command_with_submit_is_not_tabs() {
    let base = fixture("permiso_contexto");
    for line in [
        "   echo uno   dos   Submit",
        "   Ask   uno   \x1b[7m dos \x1b[0m   Submit",
    ] {
        let text = base.replace("Generate old/new SQL pairs for all cases", line);
        assert_ne!(text, base);
        let m = parse(&text).unwrap();
        assert_eq!(m.kind, Kind::Permission, "{line}");
        assert!(m.tabs.is_empty() && !m.arrows(), "{line}");
        assert_eq!(m.title.as_deref(), Some("Do you want to proceed?"));
    }
    let text = [
        "────────────────────────────────────────",
        "  Ask   Uno   Submit",
        "",
        "  Elige uno",
        "  ❯ 1. Uno",
        "    2. Dos",
        "",
        "  Enter to select · Esc to cancel",
    ]
    .join("\n");
    let m = parse(&text).unwrap();
    assert_eq!(m.kind, Kind::Menu);
    assert!(m.tabs.is_empty() && !m.arrows());
    assert_eq!(m.title.as_deref(), Some("Elige uno"));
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

// ---------- Las pantallas de verdad, paso a paso ----------

fn real(name: &str) -> Menu {
    parse(&fixture(&format!("pestanas_{name}"))).unwrap()
}

fn checks(m: &Menu) -> Vec<Option<bool>> {
    m.options.iter().map(|o| o.checked).collect()
}

const FRUTAS: &str = "¿Qué frutas te gustan?";
const COLOR: &str = "¿Qué color prefieres?";
const FRUTAS_ALONE: &str = "Qué frutas te gustan?";
const COLOR_ALONE: &str = "Qué color prefieres?";

/// 1: la primera pestaña, de varias respuestas, sin nada marcado.
#[test]
fn real_first_tab() {
    let m = real("1_frutas");
    assert_eq!(m.kind, Kind::Question);
    assert_eq!(m.title.as_deref(), Some(FRUTAS));
    assert_eq!(tabs(&m), [("Frutas", false, true), ("Color", false, false)]);
    assert!(m.multi && m.arrows());
    assert_eq!(
        m.options
            .iter()
            .map(|o| o.label.as_str())
            .collect::<Vec<_>>(),
        ["Manzana", "Pera", "Uva", "Type something else"]
    );
    assert_eq!(checks(&m), [Some(false); 4]);
    assert!(m.options[3].input && !m.options[2].input);
    assert_eq!(m.options[0].detail.as_deref(), Some("Manzana"));
    assert_eq!(m.options[3].detail, None);
    assert_eq!((m.selected_row(), m.nav_row()), (Some(0), Some(4)));
    assert!(!submit_tab(&fixture("pestanas_1_frutas")));
}

/// 2 a 4: marcar con Space y con los números; con algo marcado, la pestaña lleva « ✔» aunque
/// siga siendo la activa.
#[test]
fn real_checked_boxes() {
    let m = real("2_manzana_marcada");
    assert_eq!(
        checks(&m),
        [Some(true), Some(false), Some(false), Some(false)]
    );
    assert_eq!(tabs(&m), [("Frutas", true, true), ("Color", false, false)]);
    assert_eq!(m.options[0].label, "Manzana");
    let m = real("3_tecla_1");
    assert_eq!(checks(&m), [Some(false); 4]);
    assert_eq!(tabs(&m), [("Frutas", false, true), ("Color", false, false)]);
    let m = real("4_tecla_2");
    assert_eq!(
        checks(&m),
        [Some(false), Some(true), Some(false), Some(false)]
    );
    assert_eq!(m.selected_row(), Some(0), "el número no mueve el cursor");
}

/// 5 a 7: con el cursor en el campo de texto o en «Next» la ayuda ya no dice «←/→ to switch»,
/// pero sigue siendo la versión de ahora; lo escrito («Kiwi») es el campo de texto, marcado.
#[test]
fn real_text_and_next() {
    let m = real("5_cursor_texto");
    assert_eq!(m.selected_row(), Some(3));
    assert!(m.options[3].input && m.arrows());
    assert_eq!(
        m.hint.as_deref(),
        Some("↑/↓ to navigate · Enter to confirm · ctrl+g to edit in Vim · Esc to cancel")
    );
    let m = real("6_escrito");
    assert_eq!(m.options[3].label, "Kiwi");
    assert!(m.options[3].input && m.arrows());
    assert_eq!(
        checks(&m),
        [Some(false), Some(true), Some(false), Some(true)]
    );
    let m = real("7_cursor_next");
    assert_eq!(m.selected_row(), m.nav_row());
    assert_eq!(m.input(), Some(3));
    assert!(m.shows_question(FRUTAS));
}

/// 8: la segunda pestaña, de una respuesta: sin casillas.
#[test]
fn real_single_tab() {
    let m = real("8_color");
    assert_eq!(m.kind, Kind::Question);
    assert_eq!(m.title.as_deref(), Some(COLOR));
    assert_eq!(tabs(&m), [("Frutas", true, false), ("Color", false, true)]);
    assert!(!m.multi && m.arrows());
    assert_eq!(checks(&m), [None; 3]);
    assert_eq!(m.input(), Some(2));
    assert_eq!(m.nav_row(), None);
}

/// 10, 12, 13, 14, 16 y 18: las sueltas (la cabecera «Ask · Color», sin pestañas) son de la
/// versión de ahora; el campo de texto es la última opción (en las de varias, la de encima de
/// «Submit»), escriba lo que escriba. 11, 17 y 19: contestada, ya no hay menú.
#[test]
fn real_alone() {
    let m = real("10_suelta_una");
    assert_eq!(m.kind, Kind::Question);
    assert_eq!(m.title.as_deref(), Some(COLOR_ALONE));
    assert!(m.tabs.is_empty() && !m.multi && m.arrows());
    assert_eq!(m.input(), Some(2));
    assert_eq!((m.selected_row(), m.nav_row()), (Some(0), None));
    assert_eq!(
        m.hint.as_deref(),
        Some("↑/↓ to navigate · Enter to select · Esc to cancel")
    );
    let m = real("12_suelta_varias");
    assert_eq!(m.kind, Kind::Question);
    assert_eq!(m.title.as_deref(), Some(FRUTAS_ALONE));
    assert!(m.tabs.is_empty() && m.multi && m.arrows());
    assert_eq!(checks(&m), [Some(false); 4]);
    assert_eq!(m.input(), Some(3));
    assert_eq!((m.selected_row(), m.nav_row()), (Some(0), Some(4)));
    assert_eq!(
        m.hint.as_deref(),
        Some("↑/↓ to navigate · Space to toggle · Esc to cancel")
    );
    let m = real("13_suelta_kiwi");
    assert_eq!(m.options[3].label, "Kiwi");
    assert_eq!(m.input(), Some(3));
    assert_eq!(
        checks(&m),
        [Some(false), Some(true), Some(false), Some(true)]
    );
    assert_eq!(m.selected_row(), Some(3));
    assert!(m.arrows());
    for name in ["14_suelta_ctrlu", "15_suelta_borrado"] {
        let m = real(name);
        assert_eq!(m.options[3].label, "Type something else");
        assert_eq!(
            checks(&m),
            [Some(false), Some(true), Some(false), Some(false)]
        );
        assert_eq!(m.selected_row(), Some(3));
        assert_eq!(
            m.hint.as_deref(),
            Some("↑/↓ to navigate · Enter to confirm · ctrl+g to edit in Vim · Esc to cancel")
        );
    }
    let m = real("16_suelta_cursor_submit");
    assert_eq!(m.options[3].label, "Mango");
    assert_eq!(m.input(), Some(3));
    assert_eq!(m.selected_row(), m.nav_row());
    assert_eq!(
        m.hint.as_deref(),
        Some("↑/↓ to navigate · Enter to confirm · Esc to cancel")
    );
    assert!(m.arrows() && m.shows_question(FRUTAS_ALONE));
    let m = real("18_suelta_una_texto");
    assert_eq!(m.kind, Kind::Question);
    assert_eq!(m.options[2].label, "Verde");
    assert_eq!(m.input(), Some(2));
    assert_eq!(m.selected_row(), Some(2));
    assert!(!m.multi && m.arrows());
    assert_eq!(
        m.hint.as_deref(),
        Some("↑/↓ to navigate · Enter to submit · ctrl+g to edit in Vim · Esc to cancel")
    );
    for name in [
        "11_suelta_una_tecla2",
        "17_suelta_enviada",
        "19_suelta_una_texto_enviada",
    ] {
        assert_eq!(parse(&fixture(&format!("pestanas_{name}"))), None, "{name}");
    }
}

/// Una pregunta que empieza como un permiso («Do you want to…») sigue siendo pregunta, con sus
/// pestañas o su cabecera.
#[test]
fn a_question_that_sounds_like_a_permission() {
    const Q: &str = "Do you want to keep it?";
    for (name, from) in [("1_frutas", FRUTAS), ("8_color", COLOR)] {
        let m = parse(&fixture(&format!("pestanas_{name}")).replace(from, Q)).unwrap();
        assert_eq!(m.kind, Kind::Question, "{name}");
        assert_eq!(m.title.as_deref(), Some(Q));
        assert_eq!(m.tabs.len(), 2, "{name}");
        assert!(m.arrows(), "{name}");
    }
    for (name, from, typed) in [
        ("13_suelta_kiwi", FRUTAS_ALONE, 3),
        ("18_suelta_una_texto", COLOR_ALONE, 2),
    ] {
        let m = parse(&fixture(&format!("pestanas_{name}")).replace(from, Q)).unwrap();
        assert_eq!(m.kind, Kind::Question, "{name}");
        assert_eq!(m.input(), Some(typed), "{name}");
        assert!(m.arrows(), "{name}");
    }
}

/// 9: la pestaña «Submit»: el repaso, con «Submit answers».
#[test]
fn real_submit_tab() {
    let m = real("9_submit");
    assert_eq!(m.kind, Kind::Review);
    assert_eq!(tabs(&m), [("Frutas", true, false), ("Color", true, false)]);
    assert_eq!(
        m.options
            .iter()
            .map(|o| o.label.as_str())
            .collect::<Vec<_>>(),
        ["Submit answers", "Cancel"]
    );
    assert_eq!(m.submit_option(), Some(0));
    assert!(submit_tab(&fixture("pestanas_9_submit")));
    assert!(!submit_tab(&fixture("pestanas_8_color")));
}

// ---------- Contestarlas, con un Claude de mentira que las pinta así ----------

struct Q {
    header: &'static str,
    question: &'static str,
    multi: bool,
    options: Vec<&'static str>,
}

/// Lo que pinta y hace Claude Code 2.1.340 con AskUserQuestion, como en las pantallas de
/// verdad: en las de varias, Space y los números marcan (los números sin mover el cursor),
/// escribir en «Type something else» lo marca, Ctrl+U lo vacía y lo desmarca y Enter en «Next»
/// pasa a la siguiente; en las de una, Enter elige; en «Submit», «Submit answers» manda y
/// «Cancel» deja lo escrito en la caja. Una pregunta suelta (`alone`) lleva la cabecera
/// «Ask · Color» en vez de pestañas, «Submit» en vez de «Next» (y manda) y, si es de una, su
/// número la elige y manda (en una de una con pestañas no se ha visto: aquí no hace nada).
struct Ask {
    qs: Vec<Q>,
    alone: bool,
    /// La pestaña activa; `qs.len()` es «Submit».
    tab: usize,
    /// La fila del cursor en la pestaña: las opciones, el campo de texto y, en las de varias,
    /// «Next».
    cursor: usize,
    checked: Vec<Vec<bool>>,
    text: Vec<String>,
    /// La respuesta de cada pregunta de una sola.
    picked: Vec<Option<String>>,
    /// Lo que se mandó al final (con «Submit answers»).
    submitted: Option<Vec<Vec<String>>>,
    /// Lo que quedó en la caja al cancelar.
    cancelled: Option<String>,
    keys: Vec<Vec<u8>>,
    /// Un Claude que no atiende Ctrl+U.
    deaf_ctrl_u: bool,
    /// Líneas de más entre la cabecera de una suelta y su pregunta (para dejarla lejos).
    filler: usize,
}

const HEAD: &str = "\
\x1b[1mClaude Code\x1b[0m v2.1.340
\x1b[38;5;246m/home/ana/prueba\x1b[39m

  Thought for 4s

";

impl Ask {
    fn new() -> Self {
        Self::with(vec![
            Q {
                header: "Frutas",
                question: FRUTAS,
                multi: true,
                options: vec!["Manzana", "Pera", "Uva"],
            },
            Q {
                header: "Color",
                question: COLOR,
                multi: false,
                options: vec!["Rojo", "Azul"],
            },
        ])
    }

    /// Una pregunta suelta, como en las pantallas 10 a 19.
    fn alone(multi: bool) -> Self {
        let q = if multi {
            Q {
                header: "Frutas",
                question: FRUTAS_ALONE,
                multi: true,
                options: vec!["Manzana", "Pera", "Uva"],
            }
        } else {
            Q {
                header: "Color",
                question: COLOR_ALONE,
                multi: false,
                options: vec!["Rojo", "Azul"],
            }
        };
        Self {
            alone: true,
            ..Self::with(vec![q])
        }
    }

    fn with(qs: Vec<Q>) -> Self {
        let checked = qs
            .iter()
            .map(|q| vec![false; q.options.len() + 1])
            .collect();
        Self {
            text: vec![String::new(); qs.len()],
            picked: vec![None; qs.len()],
            qs,
            alone: false,
            tab: 0,
            cursor: 0,
            checked,
            submitted: None,
            cancelled: None,
            keys: Vec::new(),
            deaf_ctrl_u: false,
            filler: 0,
        }
    }

    fn rows(&self) -> usize {
        match self.qs.get(self.tab) {
            Some(q) => q.options.len() + 1 + usize::from(q.multi),
            None => 2,
        }
    }

    /// Las respuestas de la pregunta `t` (vacío si aún no tiene).
    fn answers(&self, t: usize) -> Vec<String> {
        let q = &self.qs[t];
        if !q.multi {
            return self.picked[t].iter().cloned().collect();
        }
        let n = q.options.len();
        let mut out: Vec<String> = (0..n)
            .filter(|&i| self.checked[t][i])
            .map(|i| q.options[i].to_owned())
            .collect();
        let text = self.text[t].trim();
        if self.checked[t][n] && !text.is_empty() {
            out.push(text.to_owned());
        }
        out
    }

    fn screen(&self) -> String {
        let mut out = vec![HEAD.to_owned(), "─".repeat(120)];
        if self.submitted.is_some() || self.cancelled.is_some() {
            out.pop();
            out.push("─".repeat(120));
            out.push(format!("❯ {}", self.cancelled.as_deref().unwrap_or("")));
            out.push("─".repeat(120));
            out.push("  ⏵⏵ auto mode on (shift+tab to cycle) · ? for shortcuts".into());
            return out.join("\n");
        }
        if self.alone {
            out.push(format!(
                "  \x1b[1mAsk\x1b[0m\x1b[38;5;246m · \x1b[39m{}",
                self.qs[0].header
            ));
            out.extend((0..self.filler).map(|i| format!("  (texto de antes {i})")));
        }
        let mut tabs = "  \x1b[1mAsk\x1b[0m".to_owned();
        let names = self
            .qs
            .iter()
            .enumerate()
            .map(|(i, q)| {
                if self.answers(i).is_empty() {
                    q.header.to_owned()
                } else {
                    format!("{} ✔", q.header)
                }
            })
            .chain(["Submit".to_owned()]);
        for (i, name) in names.enumerate() {
            if i == self.tab {
                tabs.push_str(&format!(" \x1b[1;7m {name} \x1b[0m"));
            } else {
                tabs.push_str(&format!("  {name} "));
            }
        }
        if !self.alone {
            out.push(tabs);
        }
        out.push(String::new());
        let cur = |row: usize| if row == self.cursor { "❯" } else { " " };
        const SWITCH: &str = "  ↑/↓ to navigate · ←/→ to switch · Enter to select · Esc to cancel";
        let Some(q) = self.qs.get(self.tab) else {
            for (i, q) in self.qs.iter().enumerate() {
                let label = format!("{}:", q.header);
                out.push(format!("  {label:<8} {}", self.answers(i).join(", ")));
            }
            out.push(String::new());
            out.push(format!("  {} 1. Submit answers", cur(0)));
            out.push(format!("  {} 2. Cancel", cur(1)));
            out.push(String::new());
            out.push(SWITCH.into());
            return out.join("\n");
        };
        out.push(format!("  {}", q.question));
        let n = q.options.len();
        let boxed = |row: usize| {
            if !q.multi {
                ""
            } else if self.checked[self.tab][row] {
                "\x1b[38;5;114m[✔]\x1b[39m "
            } else {
                "[ ] "
            }
        };
        let col = if q.multi { 11 } else { 7 };
        for (row, label) in q.options.iter().enumerate() {
            out.push(format!("  {} {}. {}{label}", cur(row), row + 1, boxed(row)));
            out.push(format!("{}{label}", " ".repeat(col)));
        }
        let text = &self.text[self.tab];
        let free = if text.is_empty() {
            "Type something else"
        } else {
            text
        };
        // Lo escrito, si es largo, sigue debajo (como en una pantalla estrecha).
        let head = format!("  {} {}. {}", cur(n), n + 1, boxed(n));
        let at = free
            .char_indices()
            .rfind(|(i, c)| *c == ' ' && *i <= 24)
            .filter(|_| free.chars().count() > 30);
        match at {
            Some((at, _)) => {
                out.push(format!("{head}{}", &free[..at]));
                out.push(format!("{}{}", " ".repeat(col), &free[at + 1..]));
            }
            None => out.push(format!("{head}{free}")),
        }
        if q.multi {
            let nav = if self.alone { "Submit" } else { "Next" };
            out.push(format!("  {}    \x1b[1m{nav}\x1b[0m", cur(n + 1)));
        }
        out.push(String::new());
        out.push(if !q.multi && !self.alone {
            SWITCH.into()
        } else if !q.multi && self.cursor == n {
            "  ↑/↓ to navigate · Enter to submit · ctrl+g to edit in Vim · Esc to cancel".into()
        } else if !q.multi {
            "  ↑/↓ to navigate · Enter to select · Esc to cancel".into()
        } else if self.cursor == n {
            "  ↑/↓ to navigate · Enter to confirm · ctrl+g to edit in Vim · Esc to cancel".into()
        } else if self.cursor == n + 1 {
            "  ↑/↓ to navigate · Enter to confirm · Esc to cancel".into()
        } else if self.alone {
            "  ↑/↓ to navigate · Space to toggle · Esc to cancel".into()
        } else {
            "  ↑/↓ to navigate · ←/→ to switch · Space to toggle · Esc to cancel".into()
        });
        out.join("\n")
    }

    /// Contestada la de la pestaña: a la siguiente (o, si es suelta, se manda).
    fn next_tab(&mut self) {
        if self.alone {
            self.submitted = Some(vec![self.answers(0)]);
            return;
        }
        self.tab += 1;
        self.cursor = 0;
    }

    fn key(&mut self, k: &[u8]) {
        self.keys.push(k.to_vec());
        if self.submitted.is_some() || self.cancelled.is_some() {
            return;
        }
        let rows = self.rows();
        match k {
            b"\x1b[A" => self.cursor = self.cursor.saturating_sub(1),
            b"\x1b[B" => self.cursor = (self.cursor + 1).min(rows - 1),
            b"\x1b[C" if !self.alone && self.tab < self.qs.len() => self.next_tab(),
            b"\x1b[D" if self.tab > 0 => {
                self.tab -= 1;
                self.cursor = 0;
            }
            b"\r" => self.enter(),
            b"\x7f" => {
                if self.on_text() {
                    self.text[self.tab].pop();
                }
            }
            // Ctrl+U, en el campo de texto: lo vacía y lo desmarca (pantallas 13 y 14).
            b"\x15" => {
                if self.on_text() && !self.deaf_ctrl_u {
                    let n = self.qs[self.tab].options.len();
                    self.text[self.tab].clear();
                    self.checked[self.tab][n] = false;
                }
            }
            _ => {
                for c in String::from_utf8_lossy(k).chars() {
                    self.char(c);
                }
            }
        }
    }

    fn on_text(&self) -> bool {
        self.qs
            .get(self.tab)
            .is_some_and(|q| self.cursor == q.options.len())
    }

    fn enter(&mut self) {
        let Some(q) = self.qs.get(self.tab) else {
            if self.cursor == 0 {
                self.submitted = Some((0..self.qs.len()).map(|t| self.answers(t)).collect());
            } else {
                self.cancelled = Some(self.text.concat());
            }
            return;
        };
        let n = q.options.len();
        if q.multi {
            if self.cursor == n + 1 {
                self.next_tab();
            }
        } else if self.cursor < n {
            self.picked[self.tab] = Some(q.options[self.cursor].to_owned());
            self.next_tab();
        } else if !self.text[self.tab].trim().is_empty() {
            self.picked[self.tab] = Some(self.text[self.tab].trim().to_owned());
            self.next_tab();
        }
    }

    fn char(&mut self, c: char) {
        let Some(q) = self.qs.get(self.tab) else {
            return;
        };
        let (n, multi) = (q.options.len(), q.multi);
        if self.on_text() && !c.is_control() {
            // En el campo de texto, lo que se teclea (y en las de varias, lo marca).
            self.text[self.tab].push(c);
            if multi {
                self.checked[self.tab][n] = true;
            }
            return;
        }
        if !multi {
            // Su número elige en una suelta (pantalla 11).
            if self.alone
                && let Some(d) = c.to_digit(10).filter(|d| (1..=n as u32).contains(d))
            {
                let label = self.qs[self.tab].options[d as usize - 1].to_owned();
                self.picked[self.tab] = Some(label);
                self.next_tab();
            }
            return;
        }
        if c == ' ' && self.cursor < n {
            let x = &mut self.checked[self.tab][self.cursor];
            *x = !*x;
        } else if let Some(d) = c.to_digit(10).filter(|d| (1..=n as u32).contains(d)) {
            let x = &mut self.checked[self.tab][d as usize - 1];
            *x = !*x;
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

/// El Claude de mentira pinta lo mismo que el de verdad: en cada paso de las pantallas reales,
/// nido lee de las dos el mismo menú.
#[test]
fn the_fake_paints_like_the_real_one() {
    let mut a = Ask::new();
    let same = |a: &Ask, name: &str| {
        assert_eq!(parse(&a.screen()), Some(real(name)), "{name}");
    };
    same(&a, "1_frutas");
    a.key(b" ");
    same(&a, "2_manzana_marcada");
    a.key(b"1");
    same(&a, "3_tecla_1");
    a.key(b"2");
    same(&a, "4_tecla_2");
    for _ in 0..3 {
        a.key(DOWN);
    }
    same(&a, "5_cursor_texto");
    a.key(b"Kiwi");
    same(&a, "6_escrito");
    a.key(DOWN);
    same(&a, "7_cursor_next");
    a.key(b"\r");
    same(&a, "8_color");
    a.key(DOWN);
    a.key(b"\r");
    same(&a, "9_submit");
    // Cancel deja lo escrito en la caja.
    a.key(DOWN);
    a.key(b"\r");
    assert_eq!(a.cancelled.as_deref(), Some("Kiwi"));
}

fn frutas(choose: &[&str], text: Option<&str>) -> QuestionAnswer {
    QuestionAnswer {
        question: FRUTAS.into(),
        choose: choose.iter().map(|s| (*s).to_owned()).collect(),
        text: text.map(str::to_owned),
    }
}

fn color(choose: &str) -> QuestionAnswer {
    QuestionAnswer {
        question: COLOR.into(),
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

fn sent(frutas: &[&str], color: &str) -> Option<Vec<Vec<String>>> {
    Some(vec![
        frutas.iter().map(|s| (*s).to_owned()).collect(),
        vec![color.to_owned()],
    ])
}

/// De punta a punta, como en las pantallas de verdad: Pera (a su fila y Space), «Kiwi» en el
/// campo de texto, «Next», Azul (abajo y Enter) y «Submit answers». Ni un número.
#[tokio::test(start_paused = true)]
async fn answers_end_to_end_like_the_real_one() {
    let c = Arc::new(Mutex::new(Ask::new()));
    let mut scr = screen_of(&c);
    let req = request(vec![frutas(&["Pera"], Some("Kiwi")), color("Azul")]);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    let c = c.lock().unwrap();
    assert_eq!(c.submitted, sent(&["Pera", "Kiwi"], "Azul"));
    let keys: Vec<&[u8]> = c.keys.iter().map(Vec::as_slice).collect();
    assert_eq!(
        keys,
        [
            DOWN, b" ", DOWN, DOWN, b"Kiwi", DOWN, b"\r", DOWN, b"\r", b"\r"
        ],
        "{:?}",
        c.keys
    );
}

/// Una pestaña por petición, como la app y la web (que solo ven la de la pantalla): la primera
/// pasa a la segunda; la segunda, la última, manda.
#[tokio::test(start_paused = true)]
async fn answers_one_tab_at_a_time() {
    let c = Arc::new(Mutex::new(Ask::new()));
    let mut scr = screen_of(&c);
    let first = request(vec![frutas(&["Manzana", "Uva"], None)]);
    assert_eq!(answer(&mut scr, &first).await, Ok(()));
    assert_eq!(c.lock().unwrap().tab, 1);
    assert_eq!(c.lock().unwrap().submitted, None);
    // Lo que ve entonces la app: la segunda activa y la primera contestada.
    let m = parse(&c.lock().unwrap().screen()).unwrap();
    assert_eq!(tabs(&m), [("Frutas", true, false), ("Color", false, true)]);
    assert!(!m.multi);
    let second = request(vec![color("Rojo")]);
    assert_eq!(answer(&mut scr, &second).await, Ok(()));
    assert_eq!(
        c.lock().unwrap().submitted,
        sent(&["Manzana", "Uva"], "Rojo")
    );
}

/// Desmarcar lo que ya venía marcado (con el cursor en el campo de texto, sin escribir en él).
#[tokio::test(start_paused = true)]
async fn unchecks_what_is_not_chosen() {
    let c = Arc::new(Mutex::new(Ask::new()));
    {
        let mut c = c.lock().unwrap();
        c.checked[0][0] = true;
        c.checked[0][1] = true;
        c.cursor = 3;
    }
    let mut scr = screen_of(&c);
    let req = request(vec![frutas(&["Uva"], None), color("Azul")]);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    let c = c.lock().unwrap();
    assert_eq!(c.submitted, sent(&["Uva"], "Azul"));
    assert_eq!(c.text[0], "");
}

/// Solo texto, en las dos: en la de varias se marca solo; en la de una, se escribe y Enter.
#[tokio::test(start_paused = true)]
async fn only_text() {
    let c = Arc::new(Mutex::new(Ask::new()));
    let mut scr = screen_of(&c);
    let req = request(vec![
        frutas(&[], Some("solo esto")),
        QuestionAnswer {
            question: COLOR.into(),
            choose: vec![],
            text: Some("verde".into()),
        },
    ]);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    assert_eq!(c.lock().unwrap().submitted, sent(&["solo esto"], "verde"));
}

/// Una opción que la pestaña no tiene: error sin teclear nada.
#[tokio::test(start_paused = true)]
async fn an_unknown_option_types_nothing() {
    let c = Arc::new(Mutex::new(Ask::new()));
    let mut scr = screen_of(&c);
    let r = answer(&mut scr, &request(vec![frutas(&["Kiwi"], None)])).await;
    assert!(r.is_err());
    assert!(c.lock().unwrap().keys.is_empty());
}

/// Un reintento con el texto ya escrito (y marcado) no lo escribe otra vez.
#[tokio::test(start_paused = true)]
async fn typed_text_is_not_typed_twice() {
    let c = Arc::new(Mutex::new(Ask::new()));
    {
        let mut c = c.lock().unwrap();
        c.text[0] = "Kiwi".into();
        c.checked[0][3] = true;
    }
    let mut scr = screen_of(&c);
    let req = request(vec![frutas(&["Pera"], Some("Kiwi")), color("Azul")]);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    assert_eq!(c.lock().unwrap().submitted, sent(&["Pera", "Kiwi"], "Azul"));
}

/// Un texto propio largo, partido en dos líneas en la pantalla: se reconoce igual (también ya
/// escrito).
#[tokio::test(start_paused = true)]
async fn long_typed_text_split_in_two_lines() {
    const LONG: &str = "y también kiwi, si es de temporada y no está demasiado verde";
    let c = Arc::new(Mutex::new(Ask::new()));
    let mut scr = screen_of(&c);
    let req = request(vec![frutas(&["Uva"], Some(LONG)), color("Rojo")]);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    assert_eq!(c.lock().unwrap().submitted, sent(&["Uva", LONG], "Rojo"));
    let mut a = Ask::new();
    a.text[0] = LONG.into();
    a.checked[0][3] = true;
    let m = parse(&a.screen()).unwrap();
    assert!(m.options[3].input, "{m:#?}");
    assert_eq!(m.options[3].checked, Some(true));
    assert!(m.options[3].detail.is_some());
    assert_eq!(m.nav_row(), Some(4));
}

/// Con la pestaña «Submit» resaltada es el repaso aunque no diga «Submit answers», pero
/// entonces no hay con qué mandar (y contestar falla en vez de darlo por hecho).
#[test]
fn an_odd_submit_tab_has_nothing_to_send() {
    let odd = fixture("pestanas_9_submit")
        .replace("Submit answers", "Send")
        .replace("Cancel", "Back");
    assert!(submit_tab(&odd));
    let m = parse(&odd).unwrap();
    assert_eq!(m.kind, Kind::Review);
    assert_eq!(m.submit_option(), None);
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

// ---------- Las sueltas (pantallas 10 a 19) y lo ya escrito en el campo ----------

/// El Claude de mentira pinta las sueltas como el de verdad, paso a paso: en la de una, «2»
/// elige Azul y manda (10, 11), o el texto «Verde» y Enter (18, 19); en la de varias, Pera,
/// «Kiwi» escrito, Ctrl+U lo vacía y desmarca, «Mango», abajo a «Submit» y Enter manda (12 a 17).
#[test]
fn the_fake_paints_the_alone_ones_like_the_real_one() {
    let same = |a: &Ask, name: &str| {
        assert_eq!(parse(&a.screen()), Some(real(name)), "{name}");
    };
    let gone = |a: &Ask, name: &str| {
        assert_eq!(parse(&a.screen()), None, "{name}");
        assert_eq!(parse(&fixture(&format!("pestanas_{name}"))), None, "{name}");
    };
    let mut a = Ask::alone(false);
    same(&a, "10_suelta_una");
    a.key(b"2");
    gone(&a, "11_suelta_una_tecla2");
    assert_eq!(a.submitted, Some(vec![vec!["Azul".to_owned()]]));

    let mut a = Ask::alone(false);
    a.key(DOWN);
    a.key(DOWN);
    a.key(b"Verde");
    same(&a, "18_suelta_una_texto");
    a.key(b"\r");
    gone(&a, "19_suelta_una_texto_enviada");
    assert_eq!(a.submitted, Some(vec![vec!["Verde".to_owned()]]));

    let mut a = Ask::alone(true);
    same(&a, "12_suelta_varias");
    a.key(DOWN);
    a.key(b" ");
    a.key(DOWN);
    a.key(DOWN);
    a.key(b"Kiwi");
    same(&a, "13_suelta_kiwi");
    a.key(CTRL_U);
    same(&a, "14_suelta_ctrlu");
    same(&a, "15_suelta_borrado");
    a.key(b"Mango");
    a.key(DOWN);
    same(&a, "16_suelta_cursor_submit");
    a.key(b"\r");
    gone(&a, "17_suelta_enviada");
    assert_eq!(
        a.submitted,
        Some(vec![vec!["Pera".to_owned(), "Mango".to_owned()]])
    );
}

fn keys_of(c: &Ask) -> Vec<&[u8]> {
    c.keys.iter().map(Vec::as_slice).collect()
}

fn alone_sent(answers: &[&str]) -> Option<Vec<Vec<String>>> {
    Some(vec![answers.iter().map(|s| (*s).to_owned()).collect()])
}

fn ask(question: &str, choose: &[&str], text: Option<&str>) -> Request {
    request(vec![QuestionAnswer {
        question: question.into(),
        choose: choose.iter().map(|s| (*s).to_owned()).collect(),
        text: text.map(str::to_owned),
    }])
}

/// La suelta de una: a Azul con las flechas y Enter (ni un número), como pregunta y como opción
/// (la herramienta `answer` de MCP); con texto, a su fila, escribir y Enter.
#[tokio::test(start_paused = true)]
async fn alone_single_answer() {
    for req in [
        ask(COLOR_ALONE, &["Azul"], None),
        Request {
            option: Some("Azul".into()),
            ..Default::default()
        },
        Request {
            option: Some("2".into()),
            ..Default::default()
        },
    ] {
        let c = Arc::new(Mutex::new(Ask::alone(false)));
        let mut scr = screen_of(&c);
        assert_eq!(answer(&mut scr, &req).await, Ok(()), "{req:?}");
        let c = c.lock().unwrap();
        assert_eq!(c.submitted, alone_sent(&["Azul"]));
        assert_eq!(keys_of(&c), [DOWN, b"\r"]);
    }
    for req in [
        ask(COLOR_ALONE, &[], Some("Verde")),
        Request {
            option: Some("3".into()),
            text: Some("Verde".into()),
            ..Default::default()
        },
    ] {
        let c = Arc::new(Mutex::new(Ask::alone(false)));
        let mut scr = screen_of(&c);
        assert_eq!(answer(&mut scr, &req).await, Ok(()), "{req:?}");
        // (Por la vía de la opción, vuelve tras el Enter: leer la pantalla espera a que llegue.)
        scr.screen().await.unwrap();
        let c = c.lock().unwrap();
        assert_eq!(c.submitted, alone_sent(&["Verde"]), "{req:?}");
        assert_eq!(keys_of(&c), [DOWN, DOWN, b"Verde", b"\r"]);
    }
}

/// La suelta de varias, como en las pantallas 13 a 17: con «Kiwi» ya escrito y marcado, se pide
/// Pera y «Mango»: Pera con Space, Ctrl+U en el campo, «Mango», abajo a «Submit» y Enter.
#[tokio::test(start_paused = true)]
async fn alone_multi_like_the_real_one() {
    let c = Arc::new(Mutex::new(Ask::alone(true)));
    {
        let mut c = c.lock().unwrap();
        c.text[0] = "Kiwi".into();
        c.checked[0][3] = true;
    }
    let mut scr = screen_of(&c);
    let req = ask(FRUTAS_ALONE, &["Pera"], Some("Mango"));
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    let c = c.lock().unwrap();
    assert_eq!(c.submitted, alone_sent(&["Pera", "Mango"]));
    assert_eq!(
        keys_of(&c),
        [DOWN, b" ", DOWN, DOWN, CTRL_U, b"Mango", DOWN, b"\r"]
    );
}

/// La herramienta `answer` de MCP (una opción y el texto) con una de varias: marca esa (sin su
/// número), escribe y manda; solo el texto llega con el número del campo, que tampoco se pulsa.
#[tokio::test(start_paused = true)]
async fn mcp_answer_on_a_multi_question() {
    let c = Arc::new(Mutex::new(Ask::alone(true)));
    let mut scr = screen_of(&c);
    let req = Request {
        option: Some("Pera".into()),
        text: Some("Mango".into()),
        ..Default::default()
    };
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    assert_eq!(c.lock().unwrap().submitted, alone_sent(&["Pera", "Mango"]));
    assert!(!keys_of(&c.lock().unwrap()).contains(&&b"2"[..]));

    let c = Arc::new(Mutex::new(Ask::alone(true)));
    let mut scr = screen_of(&c);
    let req = Request {
        option: Some("4".into()),
        text: Some("Mango".into()),
        ..Default::default()
    };
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    assert_eq!(c.lock().unwrap().submitted, alone_sent(&["Mango"]));
    assert!(!keys_of(&c.lock().unwrap()).contains(&&b"4"[..]));

    // Con pestañas: la primera pasa a la segunda (sin mandar aún).
    let c = Arc::new(Mutex::new(Ask::new()));
    let mut scr = screen_of(&c);
    let req = Request {
        option: Some("Uva".into()),
        ..Default::default()
    };
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    let c = c.lock().unwrap();
    assert_eq!(
        (c.tab, c.checked[0].clone()),
        (1, vec![false, false, true, false])
    );
    assert_eq!(c.submitted, None);
}

/// Con otro texto ya escrito en el campo («Kiwi»), se vacía con Ctrl+U antes de escribir el que
/// se pide; sin texto pedido, se vacía igual (y no se manda).
#[tokio::test(start_paused = true)]
async fn replaces_or_clears_text_already_there() {
    for (text, want) in [
        (Some("Mango"), &["Pera", "Mango"][..]),
        (None, &["Pera"][..]),
    ] {
        let c = Arc::new(Mutex::new(Ask::new()));
        {
            let mut c = c.lock().unwrap();
            c.text[0] = "Kiwi".into();
            c.checked[0][3] = true;
        }
        let mut scr = screen_of(&c);
        let req = request(vec![frutas(&["Pera"], text), color("Azul")]);
        assert_eq!(answer(&mut scr, &req).await, Ok(()), "{text:?}");
        let c = c.lock().unwrap();
        assert_eq!(c.submitted, sent(want, "Azul"), "{text:?}");
        let keys = keys_of(&c);
        let at = keys.iter().position(|k| *k == CTRL_U).expect("Ctrl+U");
        if let Some(t) = text {
            assert_eq!(keys[at + 1], t.as_bytes());
        }
    }
}

/// «Kiwi» escrito pero sin marcar no vale: se vacía y se escribe otra vez (marcándolo).
#[tokio::test(start_paused = true)]
async fn typed_but_unchecked_is_typed_again() {
    let c = Arc::new(Mutex::new(Ask::new()));
    c.lock().unwrap().text[0] = "Kiwi".into();
    let mut scr = screen_of(&c);
    let req = request(vec![frutas(&[], Some("Kiwi")), color("Rojo")]);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    let c = c.lock().unwrap();
    assert_eq!(c.submitted, sent(&["Kiwi"], "Rojo"));
    assert!(keys_of(&c).contains(&CTRL_U));
}

/// Si Ctrl+U no vacía el campo (otra versión de Claude), para sin escribir detrás.
#[tokio::test(start_paused = true)]
async fn a_field_that_does_not_clear_stops() {
    let c = Arc::new(Mutex::new(Ask::new()));
    {
        let mut c = c.lock().unwrap();
        c.text[0] = "Kiwi".into();
        c.checked[0][3] = true;
        c.deaf_ctrl_u = true;
    }
    let mut scr = screen_of(&c);
    let req = request(vec![frutas(&["Pera"], Some("Mango")), color("Azul")]);
    let r = answer(&mut scr, &req).await;
    assert_eq!(r, Err("no se pudo vaciar el campo de texto".into()));
    let c = c.lock().unwrap();
    assert_eq!(c.text[0], "Kiwi");
    assert_eq!(c.tab, 0);
}

/// Lo escrito se compara entero (sin contar los espacios), no por su principio: «Kiwi verde» no
/// es «Kiwi»; cortado con «…», el principio sí vale.
#[test]
fn shown_text_comparison() {
    assert!(shows_text("Kiwi ", "Kiwi"));
    assert!(!shows_text("Kiwi verde ", "Kiwi"));
    assert!(!shows_text("Kiwi ", "Kiwi verde"));
    assert!(shows_text(
        "y también kiwi, si es de te mporada",
        "y también kiwi, si es de temporada"
    ));
    assert!(shows_text(
        "y también kiwi, si…",
        "y también kiwi, si es de temporada"
    ));
    assert!(!shows_text("y también pera…", "y también kiwi"));
}

/// En una suelta de varias con la cabecera lejos (fuera de las líneas en que se busca), el campo
/// de texto sigue siendo la fila de encima de «Submit», escriba lo que escriba: lo ya escrito
/// («Kiwi») se vacía si no se pide texto.
#[tokio::test(start_paused = true)]
async fn alone_multi_with_the_header_far_away() {
    let c = Arc::new(Mutex::new(Ask::alone(true)));
    {
        let mut c = c.lock().unwrap();
        c.text[0] = "Kiwi".into();
        c.checked[0][3] = true;
        c.filler = 12;
    }
    let m = parse(&c.lock().unwrap().screen()).unwrap();
    assert!(!m.arrows(), "la cabecera no se ve");
    assert_eq!(m.kind, Kind::Question);
    assert_eq!(m.title.as_deref(), Some(FRUTAS_ALONE));
    assert_eq!(m.input(), Some(3));
    assert_eq!(m.options[3].label, "Kiwi");
    let mut scr = screen_of(&c);
    let req = ask(FRUTAS_ALONE, &["Pera"], None);
    assert_eq!(answer(&mut scr, &req).await, Ok(()));
    let c = c.lock().unwrap();
    assert_eq!(c.submitted, alone_sent(&["Pera"]));
    assert_eq!(c.text[0], "");
    assert!(keys_of(&c).contains(&CTRL_U));
}
