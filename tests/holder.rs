//! El guardián de punta a punta, con bash en un directorio temporal.

// Con bash, sockets Unix y señales: solo en Unix.
#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use nido::holder::{self, HolderConfig};
use nido::proto::{self, Frame, Hello, HistoryRequest, Role, Size};
use tokio::net::UnixStream;

struct Client {
    stream: UnixStream,
    seen: String,
}

impl Client {
    async fn connect(socket: &Path, role: Role, cols: u16, rows: u16) -> (Client, String) {
        let mut stream = None;
        for _ in 0..100 {
            if let Ok(s) = UnixStream::connect(socket).await {
                stream = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let mut stream = stream.expect("el guardián no abrió su socket");
        proto::write_frame(&mut stream, &Frame::Hello(Hello { role, cols, rows }))
            .await
            .unwrap();
        let snapshot = match proto::read_frame(&mut stream).await.unwrap() {
            Some(Frame::Snapshot(b)) => String::from_utf8_lossy(&b).into_owned(),
            other => panic!("se esperaba Snapshot, llegó {other:?}"),
        };
        (
            Client {
                stream,
                seen: String::new(),
            },
            snapshot,
        )
    }

    async fn send(&mut self, frame: Frame) {
        proto::write_frame(&mut self.stream, &frame).await.unwrap();
    }

    async fn type_line(&mut self, line: &str) {
        self.send(Frame::Input(format!("{line}\r").into_bytes()))
            .await;
    }

    /// Lee tramas hasta que la salida acumulada contenga `needle`.
    async fn wait_for(&mut self, needle: &str) {
        let res = tokio::time::timeout(Duration::from_secs(10), async {
            while !self.seen.contains(needle) {
                match proto::read_frame(&mut self.stream).await.unwrap() {
                    Some(Frame::Output(b)) => self.seen.push_str(&String::from_utf8_lossy(&b)),
                    Some(_) => {}
                    None => panic!("el guardián cerró sin mostrar {needle:?}"),
                }
            }
        })
        .await;
        assert!(
            res.is_ok(),
            "no apareció {needle:?}; llegó: {:?}",
            self.seen
        );
    }

    async fn history(&mut self, all: bool) -> String {
        self.ask(HistoryRequest {
            all,
            screen: false,
            launch: None,
            cursor: false,
        })
        .await
    }

    async fn ask(&mut self, req: HistoryRequest) -> String {
        self.send(Frame::HistoryRequest(req)).await;
        loop {
            match proto::read_frame(&mut self.stream).await.unwrap() {
                Some(Frame::History(b)) => return String::from_utf8_lossy(&b).into_owned(),
                Some(_) => {}
                None => panic!("cerró sin historial"),
            }
        }
    }

    async fn wait_exit(&mut self) -> Option<i32> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match proto::read_frame(&mut self.stream).await.unwrap() {
                    Some(Frame::Exit(e)) => return e.code,
                    Some(_) => {}
                    None => panic!("cerró sin Exit"),
                }
            }
        })
        .await
        .expect("no llegó el Exit")
    }
}

fn config(dir: &Path) -> HolderConfig {
    HolderConfig {
        id: "prueba".into(),
        cwd: dir.to_owned(),
        argv: vec!["bash".into(), "--norc".into(), "--noprofile".into()],
        env: vec![("PS1".into(), "$ ".into())],
        env_remove: vec![],
        socket: dir.join("run/prueba.sock"),
        history_file: Some(dir.join("state/history.ans")),
        history_max: 1 << 20,
        cols: 80,
        rows: 24,
        initial_input: None,
        channel: false,
        ready_file: None,
        pidfile: None,
    }
}

#[tokio::test]
async fn a_late_client_sees_what_the_first_one_did() {
    let _limit = nido::watchdog::limit(std::time::Duration::from_secs(60));
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let socket = cfg.socket.clone();
    let holder = tokio::spawn(holder::run(cfg));

    let (mut a, _) = Client::connect(&socket, Role::Driver, 80, 24).await;
    a.type_line("echo hola-$((40+2))").await;
    a.wait_for("hola-42").await;

    let (_b, snapshot) = Client::connect(&socket, Role::Viewer, 80, 24).await;
    assert!(
        snapshot.contains("hola-42"),
        "el snapshot no trae la pantalla: {snapshot:?}"
    );

    a.type_line("exit 3").await;
    assert_eq!(a.wait_exit().await, Some(3));
    assert_eq!(holder.await.unwrap().unwrap(), Some(3));
    assert!(!socket.exists(), "el socket debería haberse borrado");
}

/// Lo que se quita (`env_remove`) no lo hereda el programa, aunque lo tenga el guardián; lo
/// que se pone (`env`), sí.
#[tokio::test]
async fn the_program_does_not_inherit_what_is_removed() {
    let _limit = nido::watchdog::limit(std::time::Duration::from_secs(60));
    // Una variable solo de esta prueba: las demás no la miran.
    unsafe { std::env::set_var("NIDO_PRUEBA_QUITAR", "heredada") };
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.env_remove = vec!["NIDO_PRUEBA_QUITAR".into()];
    cfg.env.push(("NIDO_PRUEBA_PUESTA".into(), "puesta".into()));
    let socket = cfg.socket.clone();
    let holder = tokio::spawn(holder::run(cfg));
    let (mut c, _) = Client::connect(&socket, Role::Driver, 80, 24).await;
    c.type_line("echo \"[${NIDO_PRUEBA_QUITAR:-nada}|${NIDO_PRUEBA_PUESTA:-nada}]-$((1+1))\"")
        .await;
    c.wait_for("]-2").await;
    assert!(c.seen.contains("[nada|puesta]-2"), "{:?}", c.seen);
    c.type_line("exit").await;
    assert_eq!(c.wait_exit().await, Some(0));
    holder.await.unwrap().unwrap();
}

#[tokio::test]
async fn the_screen_with_the_cursor() {
    let _limit = nido::watchdog::limit(std::time::Duration::from_secs(60));
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let socket = cfg.socket.clone();
    let holder = tokio::spawn(holder::run(cfg));

    let (mut c, _) = Client::connect(&socket, Role::Driver, 80, 24).await;
    c.type_line("clear; echo uno; printf 'dos'; read x").await;
    c.wait_for("dos").await;
    let screen = |cursor| HistoryRequest {
        all: false,
        screen: true,
        launch: None,
        cursor,
    };
    // Tras «dos», en la segunda fila: fila 2, columna 4.
    let mut got = (None, String::new());
    for _ in 0..50 {
        let t = c.ask(screen(true)).await;
        let (at, text) = proto::split_cursor(&t);
        got = (at, text.to_owned());
        if at == Some((2, 4)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(got.0, Some((2, 4)), "{:?}", got.1);
    assert!(got.1.starts_with("uno\ndos"), "{:?}", got.1);
    // Sin pedirlo, la pantalla sola, como siempre.
    let plain = c.ask(screen(false)).await;
    assert_eq!(proto::split_cursor(&plain), (None, got.1.as_str()));

    c.type_line("").await;
    c.type_line("exit").await;
    c.wait_exit().await;
    holder.await.unwrap().unwrap();
}

#[tokio::test]
async fn only_drivers_change_the_size() {
    let _limit = nido::watchdog::limit(std::time::Duration::from_secs(60));
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let socket = cfg.socket.clone();
    let holder = tokio::spawn(holder::run(cfg));

    let (mut driver, _) = Client::connect(&socket, Role::Driver, 80, 24).await;
    let (mut viewer, _) = Client::connect(&socket, Role::Viewer, 40, 10).await;
    viewer.send(Frame::Resize(Size { cols: 30, rows: 5 })).await;
    // Un viewer que escribe tampoco impone su tamaño.
    viewer.type_line("stty size; echo fin-$((0+1))").await;
    driver.wait_for("fin-1").await;
    assert!(driver.seen.contains("24 80"), "{:?}", driver.seen);

    driver
        .send(Frame::Resize(Size {
            cols: 100,
            rows: 30,
        }))
        .await;
    driver.type_line("stty size; echo fin-$((1+1))").await;
    driver.wait_for("fin-2").await;
    assert!(driver.seen.contains("30 100"), "{:?}", driver.seen);

    driver.type_line("exit").await;
    assert_eq!(driver.wait_exit().await, Some(0));
    holder.await.unwrap().unwrap();
}

#[tokio::test]
async fn history_survives_clear_and_restart() {
    let _limit = nido::watchdog::limit(std::time::Duration::from_secs(60));
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let socket = cfg.socket.clone();
    let holder = tokio::spawn(holder::run(cfg));

    let (mut c, _) = Client::connect(&socket, Role::Driver, 80, 24).await;
    c.type_line("seq 1 200 | sed 's/^/n/'; printf '\\033[3J'; echo listo-$((6*7))")
        .await;
    c.wait_for("listo-42").await;
    let all = c.history(true).await;
    assert!(
        all.contains("n1\n") && all.contains("n200"),
        "falta historial: {all:?}"
    );
    assert!(all.contains("\u{1}reset "), "falta la marca del ESC[3J");
    let current = c.history(false).await;
    assert!(
        !current.contains("n1\n"),
        "tras ESC[3J la vista actual no debería traer n1"
    );
    c.type_line("exit").await;
    c.wait_exit().await;
    holder.await.unwrap().unwrap();

    // Otra vez la misma sesión (como tras un reinicio): el historial viejo sigue ahí.
    let cfg = config(dir.path());
    let holder = tokio::spawn(holder::run(cfg));
    let (mut c, _) = Client::connect(&socket, Role::Driver, 80, 24).await;
    let all = c.history(true).await;
    assert!(
        all.contains("n200") && all.contains("\u{1}restart "),
        "{all:?}"
    );
    c.type_line("exit").await;
    c.wait_exit().await;
    holder.await.unwrap().unwrap();
}

#[tokio::test]
async fn claude_code_session_marks_do_not_reach_the_session() {
    let _limit = nido::watchdog::limit(std::time::Duration::from_secs(60));
    // Como si `nido serve` se hubiera arrancado desde una sesión de Claude Code.
    // SAFETY: solo se añaden variables que ningún otro test lee.
    unsafe {
        std::env::set_var("CLAUDECODE", "1");
        std::env::set_var("CLAUDE_CODE_CHILD_SESSION", "1");
        std::env::set_var("CLAUDE_CONFIG_DIR", "/perfil/de/prueba");
        // Y el channel de nido solo lo tiene la sesión que se lanzó con él.
        std::env::set_var("NIDO_CHANNEL", "1");
    }
    for channel in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = HolderConfig {
            channel,
            ..config(dir.path())
        };
        // Ni aunque lo traiga el entorno propio de la sesión.
        cfg.env.push(("NIDO_CHANNEL".into(), "1".into()));
        let socket = cfg.socket.clone();
        let holder = tokio::spawn(holder::run(cfg));

        let (mut a, _) = Client::connect(&socket, Role::Driver, 80, 24).await;
        a.type_line(r#"echo "marcas=${CLAUDECODE-no},${CLAUDE_CODE_CHILD_SESSION-no} perfil=$CLAUDE_CONFIG_DIR canal=${NIDO_CHANNEL-no}""#)
            .await;
        let canal = if channel { "1" } else { "no" };
        a.wait_for(&format!(
            "marcas=no,no perfil=/perfil/de/prueba canal={canal}"
        ))
        .await;

        a.type_line("exit 0").await;
        assert_eq!(a.wait_exit().await, Some(0));
        assert_eq!(holder.await.unwrap().unwrap(), Some(0));
    }
}
