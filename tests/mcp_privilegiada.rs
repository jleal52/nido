//! La sesión privilegiada de punta a punta, contra un nido de verdad en un directorio temporal:
//! `screen`, `type`, `keys` y `answer` sobre las demás sesiones (de aquí y desde otro equipo del
//! grupo, por el canal «peer»), sus «no», el `by` del WebSocket en vivo y la ruta que la marca.
//! Las sesiones corren con una «shell» falsa que lanza el `program` de su carpeta (un Claude de
//! mentira con su caja de escribir, una pregunta…) o se queda dormida.

// Con sh, sockets Unix y señales: solo en Unix.
#![cfg(unix)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::StreamExt;
use nido::client::Api;
use nido::e2e::{self, Host, Identity};
use nido::launch::{Launcher, Paths};
use nido::registry::{ClaudeLink, Session};
use nido::server::{self, AppState, PrivilegeStep, privilege_step};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// Una herramienta por la API local, desde la sesión `caller` de este equipo.
async fn tool(addr: SocketAddr, caller: &str, name: &str, args: Value) -> (u16, Value) {
    let caller = caller.to_owned();
    let path = format!("/api/v1/mcp/{name}");
    tokio::task::spawn_blocking(move || {
        let api = Api {
            addr,
            token: Some(TOKEN.into()),
        };
        api.request_with(
            "POST",
            &path,
            Some(&args),
            &[("X-Nido-Session", caller.as_str())],
            Some(Duration::from_secs(60)),
        )
        .unwrap()
    })
    .await
    .unwrap()
}

/// Una petición a la API de la web y la app (sin sesión que llama).
async fn call(addr: SocketAddr, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    call_as(addr, None, method, path, body).await
}

/// Como `call`, y con `session`, de parte de ella (`X-Nido-Session`).
async fn call_as(
    addr: SocketAddr,
    session: Option<&str>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let (method, path) = (method.to_owned(), path.to_owned());
    let session = session.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let api = Api {
            addr,
            token: Some(TOKEN.into()),
        };
        let headers: Vec<(&str, &str)> = session
            .iter()
            .map(|s| ("X-Nido-Session", s.as_str()))
            .collect();
        api.request_with(
            &method,
            &path,
            body.as_ref(),
            &headers,
            Some(Duration::from_secs(120)),
        )
        .unwrap()
    })
    .await
    .unwrap()
}

/// Lo que contesta el nido a otro equipo (`from`) por el canal «peer»: `{ok}` o `{error, code}`.
async fn ask(state: &Arc<AppState>, from: &Identity, method: &str, params: Value) -> Value {
    let (to_nido, nido_rx) = tokio::sync::mpsc::channel(4);
    let (nido_tx, mut from_nido) = tokio::sync::mpsc::channel(4);
    tokio::spawn(e2e::serve(state.clone(), nido_rx, nido_tx));
    let payload =
        json!({"method": method, "params": params, "at": nido::group::now_ms()}).to_string();
    let key = state.identity().public;
    let (dial, first) =
        e2e::Dial::start_mode(from, &key, None, e2e::MODE_PEER, payload.as_bytes()).unwrap();
    to_nido.send(first).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(60), from_nido.recv())
        .await
        .expect("a tiempo")
        .expect("contesta");
    serde_json::from_slice(&dial.finish(&reply).unwrap()).unwrap()
}

/// Al acabar (también si la prueba falla), mata los guardianes que queden.
struct KillHolders(PathBuf);

impl Drop for KillHolders {
    fn drop(&mut self) {
        let Ok(dir) = std::fs::read_dir(&self.0) else {
            return;
        };
        for e in dir.flatten() {
            if e.path().extension().is_some_and(|x| x == "pid")
                && let Some(pid) = std::fs::read_to_string(e.path())
                    .ok()
                    .and_then(|p| p.trim().parse::<i32>().ok())
            {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

fn session(name: &str, cwd: &Path, link: &ClaudeLink, privileged: bool) -> Session {
    Session {
        id: nido::registry::new_id(),
        name: name.into(),
        cwd: cwd.to_owned(),
        // Claude directamente (para `type` y `keys`); la shell falsa no mira sus argumentos.
        argv: vec!["claude".into()],
        env: vec![],
        autostart: false,
        created: 0,
        claude: Some(link.clone()),
        folder: None,
        finished: 0,
        stopped: 0,
        seen: 0,
        opened_by: None,
        alerts: vec![],
        privileged,
        provider: None,
        browser: None,
    }
}

fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

/// Un Claude de mentira con su caja de escribir: antes, 60 líneas que suben al historial; luego
/// la pantalla con la caja, que repinta con lo escrito (sin el pegado entre corchetes, y solo
/// cuando el pegado ha llegado entero, como Claude). Apunta en `got` cada byte que le llega y,
/// con Enter, lo escrito en `typed` (una línea por Enter). Con `/config`, un diálogo sin la
/// caja (que no es un menú) hasta que llega Esc.
const BOX_PROGRAM: &str = r#"#!/bin/sh
stty -icanon -echo -icrnl min 1 time 0
i=1; while [ $i -le 60 ]; do echo "línea $i"; i=$((i+1)); done
clean() { printf '%s' "$1" | tr -d '\033' | sed 's/\[20[01]~//g'; }
draw() { printf '\033[2J\033[HClaude de mentira\n\n────────────────\n❯ %s\n────────────────\n' "$1"; }
draw ''
cr=$(printf '\r')
esc=$(printf '\033')
t=''
while c=$(dd bs=1 count=1 2>/dev/null); [ -n "$c" ]; do
  printf '%s' "$c" >> got
  if [ "$c" = "$cr" ]; then
    l=$(clean "$t")
    printf '%s\n' "$l" >> typed
    t=''
    if [ "$l" = "/config" ]; then
      printf '\033[2J\033[HAjustes\n  Tema: oscuro\n  Esc para cerrar\n'
      while c=$(dd bs=1 count=1 2>/dev/null); [ -n "$c" ]; do
        printf '%s' "$c" >> got
        [ "$c" = "$esc" ] && break
      done
    fi
  else
    t="$t$c"
  fi
  case "$t" in
    *"[200~"*) case "$t" in *"[201~") ;; *) continue ;; esac ;;
  esac
  draw "$(clean "$t")"
done
exec sleep 60
"#;

/// Enseña `screen1` (una pregunta), apunta en `picked` la tecla que le llega y en `got` todo lo
/// que le llegue; luego, otra pantalla sin pregunta.
const MENU_PROGRAM: &str = r#"#!/bin/sh
stty -icanon -echo min 1 time 0
printf '\033[2J\033[H'; cat screen1
k=$(dd bs=1 count=1 2>/dev/null)
printf '%s' "$k" > picked
printf '\033[2J\033[Hlisto\n'
exec cat > got
"#;

/// Una carpeta con su `program` (y su `screen1`, si se da).
fn folder(dir: &Path, program: &str, screen1: Option<&str>) {
    std::fs::create_dir_all(dir).unwrap();
    executable(&dir.join("program"), program);
    if let Some(s) = screen1 {
        std::fs::write(dir.join("screen1"), s).unwrap();
    }
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/pantallas/{name}.txt",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

async fn read_until(path: &Path, done: impl Fn(&str) -> bool) -> String {
    let mut last = String::new();
    for _ in 0..100 {
        last = std::fs::read_to_string(path).unwrap_or_default();
        if done(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    last
}

async fn alive_soon(paths: &Paths, id: &str) -> bool {
    for _ in 0..100 {
        if nido::launch::is_alive(paths, id) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// La pantalla de la sesión hasta que cumpla `done` (con `screen`, desde `caller`).
async fn screen_until(
    addr: SocketAddr,
    caller: &str,
    id: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let mut last = Value::Null;
    for _ in 0..100 {
        let (code, r) = tool(addr, caller, "screen", json!({"session": id, "lines": 5})).await;
        if code == 200 && done(&r) {
            return r;
        }
        last = r;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("la pantalla no llegó a estar como se esperaba: {last}");
}

fn error_of(r: &(u16, Value)) -> (u16, &str) {
    (
        r.0,
        r.1["error"].as_str().unwrap_or_else(|| panic!("{r:?}")),
    )
}

#[test]
fn what_changing_the_mark_does() {
    use PrivilegeStep::*;
    // (era, la quiere, en marcha, trabajando, force)
    assert_eq!(privilege_step(true, true, true, true, false), Nothing);
    assert_eq!(privilege_step(false, false, false, false, false), Nothing);
    assert_eq!(privilege_step(false, true, false, false, false), Mark);
    assert_eq!(privilege_step(true, false, false, true, false), Mark);
    assert_eq!(privilege_step(false, true, true, false, false), Restart);
    assert_eq!(privilege_step(false, true, true, true, false), Working);
    assert_eq!(privilege_step(true, false, true, true, false), Working);
    assert_eq!(privilege_step(false, true, true, true, true), Restart);
}

#[tokio::test(flavor = "multi_thread")]
async fn privileged_session_end_to_end() {
    let _limit = nido::watchdog::limit(std::time::Duration::from_secs(300));
    let tmp = tempfile::tempdir().unwrap();
    let _cleanup = KillHolders(tmp.path().join("nido/run"));
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let shell = bin.join("shell");
    executable(
        &shell,
        "#!/bin/sh\nenv > env.txt\nif [ -x ./program ]; then exec ./program; fi\nexec sleep 60\n",
    );
    // Esta prueba es su propio proceso (un fichero de tests/): cambiar el entorno no toca a otras.
    unsafe {
        std::env::set_var("NIDO_HOME", tmp.path().join("nido"));
        std::env::set_var("NIDO_EXE", env!("CARGO_BIN_EXE_nido"));
        std::env::set_var("NIDO_NAME", "Prueba");
        std::env::set_var("SHELL", &shell);
    }
    let paths = Paths::from_env();
    let state = AppState::new(paths.clone(), Launcher::Detached, Some(TOKEN.into()), true).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    {
        let state = state.clone();
        tokio::spawn(async move {
            let app = server::router(state).into_make_service_with_connect_info::<SocketAddr>();
            axum::serve(listener, app).await.unwrap()
        });
    }
    // Otro equipo del grupo.
    let mac = Identity::load_or_create(&tmp.path().join("mac.key")).unwrap();
    state
        .group
        .add_member("mac-id", &B64.encode(mac.public), "Mac");

    let link = ClaudeLink {
        session_id: "conv-1".into(),
        config_dir: Some(tmp.path().join("claude")),
        account: None,
        inside_shell: false,
    };
    let dir = |n: &str| tmp.path().join(n);
    folder(&dir("hija"), BOX_PROGRAM, None);
    // Bajo un prompt de la shell (`❯ claude`), que esconde la pregunta a `trust_screen`.
    folder(
        &dir("confia"),
        MENU_PROGRAM,
        Some(&format!("❯ claude\n{}", fixture("confianza"))),
    );
    folder(&dir("pregunta"), MENU_PROGRAM, Some(&fixture("permiso")));
    std::fs::create_dir_all(dir("quieta")).unwrap();
    std::fs::create_dir_all(dir("par")).unwrap();
    let [director, normal, hija, confia, pregunta, par, quieta] = {
        let mut reg = state.registry.lock().await;
        let mut add = |name: &str, d: PathBuf, privileged: bool| {
            reg.add(session(name, &d, &link, privileged)).unwrap().id
        };
        [
            add("directora", dir("par"), true),
            add("normal", dir("par"), false),
            add("hija", dir("hija"), false),
            add("confia", dir("confia"), false),
            add("pregunta", dir("pregunta"), false),
            add("par", dir("par"), true),
            add("quieta", dir("quieta"), false),
        ]
    };
    for id in [&hija, &confia, &pregunta, &quieta] {
        nido::launch::start(&paths, Launcher::Detached, id, None).unwrap();
        assert!(alive_soon(&paths, id).await);
    }
    let (d, n) = (director.as_str(), normal.as_str());

    // La marca, en lo que ven la web y la app.
    let (code, list) = call(addr, "GET", "/api/v1/sessions", None).await;
    assert_eq!(code, 200);
    let listed = |id: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .cloned()
            .unwrap()
    };
    assert_eq!(listed(&director)["privileged"], true);
    assert_eq!(listed(&hija)["privileged"], false);

    // Una sesión normal: ni `screen`, ni `type`, ni `keys`; y `answer`, solo en las que abrió.
    for (t, args) in [
        ("screen", json!({"session": hija})),
        ("type", json!({"session": hija, "text": "hola"})),
        ("keys", json!({"session": hija, "keys": [{"key": "Enter"}]})),
    ] {
        let r = tool(addr, n, t, args).await;
        assert_eq!(
            error_of(&r),
            (
                403,
                format!("only a privileged session can use “{t}”").as_str()
            )
        );
    }
    let r = tool(
        addr,
        n,
        "answer",
        json!({"session": pregunta, "option": "1"}),
    )
    .await;
    assert_eq!(
        error_of(&r),
        (403, "you can only answer sessions you opened")
    );

    // `screen`: la pantalla en texto plano, el cursor y, con `lines`, lo de antes.
    let r = screen_until(addr, d, &hija, |r| {
        r["screen"].as_str().unwrap_or_default().contains("❯")
    })
    .await;
    let screen = r["screen"].as_str().unwrap();
    assert!(screen.starts_with("Claude de mentira"), "{r}");
    assert!(!screen.contains('\u{1b}'), "{r}");
    assert!(r["cursor"]["row"].as_u64().unwrap() >= 5, "{r}");
    assert!(r["cursor"]["col"].as_u64().unwrap() >= 1, "{r}");
    let before: Vec<&str> = r["before"].as_str().unwrap().lines().collect();
    assert_eq!(before.len(), 5, "{r}");
    let nums: Vec<u32> = before
        .iter()
        .map(|l| l.strip_prefix("línea ").unwrap().parse().unwrap())
        .collect();
    assert!(nums.windows(2).all(|w| w[1] == w[0] + 1), "{r}");
    assert!(r.get("question").is_none(), "{r}");
    // Sin `lines`, sin lo de antes.
    let (code, r) = tool(addr, d, "screen", json!({"session": hija})).await;
    assert_eq!(code, 200);
    assert!(r.get("before").is_none(), "{r}");

    // `keys`: lo comprueba todo antes de mandar nada.
    let r = tool(
        addr,
        d,
        "keys",
        json!({"session": hija, "keys": [{"key": "Esc"}, {"key": "F13"}]}),
    )
    .await;
    assert_eq!(error_of(&r), (400, "unknown key: “F13”"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!dir("hija").join("got").exists());
    // Las teclas, a sus secuencias, en orden.
    let (code, r) = tool(
        addr,
        d,
        "keys",
        json!({"session": hija, "keys": [{"key": "Esc"}, {"text": "/mcp"}, {"key": "Enter"}]}),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    let got = read_until(&dir("hija").join("got"), |g| g.ends_with('\r')).await;
    assert_eq!(got, "\u{1b}/mcp\r");

    // `type`: pega el texto y pulsa Enter, como el usuario.
    let (code, r) = tool(
        addr,
        d,
        "type",
        json!({"session": hija, "text": "hola mundo"}),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    let typed = read_until(&dir("hija").join("typed"), |t| t.contains("hola mundo")).await;
    assert_eq!(typed, "/mcp\nhola mundo\n");
    let got = std::fs::read_to_string(dir("hija").join("got")).unwrap();
    assert!(
        got.ends_with("\u{1b}[200~hola mundo\u{1b}[201~\r"),
        "{got:?}"
    );
    let r = tool(addr, d, "type", json!({"session": hija, "text": "  "})).await;
    assert_eq!(error_of(&r), (400, "the text is missing"));

    // Un diálogo de Claude que no es un menú (`/config`): ya vista la caja con este guardián,
    // las teclas siguen valiendo (en otra llamada, también).
    let (code, r) = tool(
        addr,
        d,
        "keys",
        json!({"session": hija, "keys": [{"text": "/config"}, {"key": "Enter"}]}),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    screen_until(addr, d, &hija, |r| {
        r["screen"].as_str().unwrap().starts_with("Ajustes")
    })
    .await;
    let (code, r) = tool(
        addr,
        d,
        "keys",
        json!({"session": hija, "keys": [{"key": "Tab"}, {"text": "x"}, {"key": "Esc"}]}),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    let got = read_until(&dir("hija").join("got"), |g| g.ends_with('\u{1b}')).await;
    assert!(got.ends_with("/config\r\tx\u{1b}"), "{got:?}");
    screen_until(addr, d, &hija, |r| {
        r["screen"]
            .as_str()
            .unwrap()
            .starts_with("Claude de mentira")
    })
    .await;

    // Ni sobre sí misma ni sobre otra privilegiada.
    for (t, args) in [
        ("screen", json!({})),
        ("type", json!({"text": "x"})),
        ("keys", json!({"keys": [{"key": "Esc"}]})),
        ("answer", json!({"option": "1"})),
    ] {
        let mut a = args.clone();
        a["session"] = director.clone().into();
        let r = tool(addr, d, t, a).await;
        assert_eq!(error_of(&r), (400, "you cannot do that to yourself"), "{t}");
        let mut a = args.clone();
        a["session"] = par.clone().into();
        let r = tool(addr, d, t, a).await;
        assert_eq!(
            error_of(&r),
            (
                403,
                "a privileged session cannot act on another privileged session"
            ),
            "{t}"
        );
    }

    // Sin la caja de Claude (ni un menú) en pantalla, ni haberla visto, ni texto ni teclas:
    // puede ser otra cosa. `Esc`, sí.
    let (code, r) = tool(
        addr,
        d,
        "keys",
        json!({"session": quieta, "keys": [{"key": "Esc"}]}),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    for (t, args) in [
        ("type", json!({"session": quieta, "text": "hola"})),
        (
            "keys",
            json!({"session": quieta, "keys": [{"key": "Enter"}]}),
        ),
    ] {
        let r = tool(addr, d, t, args).await;
        assert_eq!(
            error_of(&r),
            (
                409,
                "Claude is not ready yet: neither its input box nor a menu is on screen"
            ),
            "{t}"
        );
    }
    // Con la pregunta de confiar en la carpeta (aunque haya un prompt de la shell encima), se
    // lee, pero ni teclas, ni texto, ni `answer`.
    let r = screen_until(addr, d, &confia, |r| r.get("note").is_some()).await;
    assert!(
        r["note"].as_str().unwrap().contains("trust the folder"),
        "{r}"
    );
    for (t, args) in [
        ("type", json!({"session": confia, "text": "1"})),
        (
            "keys",
            json!({"session": confia, "keys": [{"key": "Enter"}]}),
        ),
        ("keys", json!({"session": confia, "keys": [{"key": "Esc"}]})),
    ] {
        let r = tool(addr, d, t, args).await;
        assert_eq!(
            error_of(&r),
            (
                403,
                "the screen asks whether to trust the folder: only the user answers that"
            ),
            "{t}"
        );
    }
    let r = tool(addr, d, "answer", json!({"session": confia, "option": "1"})).await;
    assert_eq!(r.0, 403, "{r:?}");
    assert!(error_of(&r).1.contains("trust the folder"), "{r:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!dir("confia").join("picked").exists());

    // Desde otro equipo: vale si su equipo dice que es privilegiada (lo saca de su registro).
    let from_mac = |privileged: Option<bool>, mut params: Value| {
        params["caller"] = json!({"id": "dir00001", "name": "jefa"});
        if let Some(p) = privileged {
            params["caller"]["privileged"] = p.into();
        }
        params
    };
    let r = ask(
        &state,
        &mac,
        "keys",
        from_mac(
            Some(true),
            json!({"session": hija, "keys": [{"text": "x"}, {"key": "Enter"}]}),
        ),
    )
    .await;
    assert!(r.get("error").is_none(), "{r}");
    let typed = read_until(&dir("hija").join("typed"), |t| t.ends_with("x\n")).await;
    assert_eq!(typed, "/mcp\nhola mundo\n/config\nx\n");
    let r = ask(
        &state,
        &mac,
        "screen",
        from_mac(Some(true), json!({"session": hija})),
    )
    .await;
    assert!(r["ok"]["screen"].as_str().unwrap().contains("❯"), "{r}");
    // Si no lo dice (o es un nido de antes, que no lo manda), no; ni aunque lo diga en los
    // argumentos.
    for params in [
        from_mac(
            Some(false),
            json!({"session": hija, "keys": [{"text": "y"}]}),
        ),
        from_mac(None, json!({"session": hija, "keys": [{"text": "y"}]})),
        from_mac(
            None,
            json!({"session": hija, "keys": [{"text": "y"}], "privileged": true}),
        ),
    ] {
        let r = ask(&state, &mac, "keys", params.clone()).await;
        let code = r["code"].as_u64().unwrap_or_else(|| panic!("{r}"));
        assert!(code == 403 || code == 400, "{params}: {r}");
    }
    let r = ask(
        &state,
        &mac,
        "keys",
        from_mac(None, json!({"session": hija, "keys": [{"text": "y"}]})),
    )
    .await;
    assert_eq!(r["code"], 403, "{r}");
    assert_eq!(r["error"], "solo una sesión privilegiada puede usar «keys»");
    // Que la de destino sea privilegiada lo dice el registro de aquí.
    let r = ask(
        &state,
        &mac,
        "screen",
        from_mac(Some(true), json!({"session": par})),
    )
    .await;
    assert_eq!(r["code"], 403, "{r}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !std::fs::read_to_string(dir("hija").join("got"))
            .unwrap()
            .contains('y')
    );

    // `answer` sin haberla abierto, y el `by` de la pantalla en vivo: solo en la primera que se
    // manda después de contestar, y no a un WebSocket que se abre luego.
    let live = |id: String| async move {
        let url = format!("ws://{addr}/api/v1/sessions/{id}/live");
        let mut req = url.into_client_request().unwrap();
        req.headers_mut()
            .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
        tokio_tungstenite::connect_async(req).await.unwrap().0
    };
    let screens = |mut ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
                   until: Duration| async move {
        let mut out = Vec::new();
        let _ = tokio::time::timeout(until, async {
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(t) = msg {
                    let v: Value = serde_json::from_str(t.as_str()).unwrap();
                    if v["type"] == "screen" {
                        out.push(v);
                    }
                }
            }
        })
        .await;
        out
    };
    let r = screen_until(addr, d, &pregunta, |r| r.get("question").is_some()).await;
    assert_eq!(r["question"]["kind"], "permission", "{r}");
    let ws = live(pregunta.clone()).await;
    let watching = tokio::spawn(screens(ws, Duration::from_secs(6)));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (code, r) = tool(
        addr,
        d,
        "answer",
        json!({"session": pregunta, "option": "1"}),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(
        read_until(&dir("pregunta").join("picked"), |p| !p.is_empty()).await,
        "1"
    );
    let late = tokio::spawn(screens(
        live(pregunta.clone()).await,
        Duration::from_secs(2),
    ));
    let seen = watching.await.unwrap();
    let by: Vec<&Value> = seen.iter().filter(|v| v.get("by").is_some()).collect();
    assert_eq!(by.len(), 1, "{seen:?}");
    assert_eq!(by[0]["by"], "directora");
    assert!(seen.first().unwrap()["menu"].is_object(), "{seen:?}");
    let late = late.await.unwrap();
    assert!(!late.is_empty());
    assert!(late.iter().all(|v| v.get("by").is_none()), "{late:?}");

    // La marca, desde la web y la app (nunca desde el MCP).
    let path = |id: &str| format!("/api/v1/sessions/{id}/privilege");
    let mark = |id: String| {
        let state = state.clone();
        async move { state.registry.lock().await.get(&id).unwrap().privileged }
    };
    // Parada: solo la marca; ya así, nada.
    let (code, r) = call(addr, "POST", &path(&normal), Some(json!({"on": true}))).await;
    assert_eq!(code, 200, "{r}");
    assert!(mark(normal.clone()).await);
    assert!(!nido::launch::is_alive(&paths, &normal));
    let (code, _) = call(addr, "POST", &path(&normal), Some(json!({"on": true}))).await;
    assert_eq!(code, 200);
    let (code, _) = call(addr, "POST", &path(&normal), Some(json!({"on": false}))).await;
    assert_eq!(code, 200);
    assert!(!mark(normal.clone()).await);
    // En marcha y trabajando (la de la shell falsa cuenta como trabajando): sin `force`, 409 con
    // `working`, y nada cambia.
    let env_txt = dir("quieta").join("env.txt");
    let env = read_until(&env_txt, |e| e.contains("NIDO_SESSION")).await;
    assert!(!env.contains("NIDO_PRIVILEGED"), "{env}");
    let (code, r) = call(addr, "POST", &path(&quieta), Some(json!({"on": true}))).await;
    assert_eq!(code, 409, "{r}");
    assert_eq!(r["working"], true, "{r}");
    assert_eq!(
        r["error"],
        "it is working: restarting it would cut its turn short"
    );
    assert!(!mark(quieta.clone()).await);
    // Con `force`: la marca y se reinicia con el modo nuevo.
    std::fs::remove_file(&env_txt).unwrap();
    let (code, r) = call(
        addr,
        "POST",
        &path(&quieta),
        Some(json!({"on": true, "force": true})),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert!(mark(quieta.clone()).await);
    assert!(alive_soon(&paths, &quieta).await);
    let env = read_until(&env_txt, |e| e.contains("NIDO_SESSION")).await;
    assert!(env.lines().any(|l| l == "NIDO_PRIVILEGED=1"), "{env}");
    // Y al quitarla, sin la marca en su entorno.
    std::fs::remove_file(&env_txt).unwrap();
    let (code, r) = call(
        addr,
        "POST",
        &path(&quieta),
        Some(json!({"on": false, "force": true})),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert!(!mark(quieta.clone()).await);
    let env = read_until(&env_txt, |e| e.contains("NIDO_SESSION")).await;
    assert!(!env.contains("NIDO_PRIVILEGED"), "{env}");
    // Si no llega a arrancar (aquí, porque su historial no se puede abrir: en su sitio hay una
    // carpeta): ponerla se deshace; quitarla se queda hecho (el lado seguro).
    for (name, was) in [("rota-quitar", true), ("rota-poner", false)] {
        std::fs::create_dir_all(dir(name)).unwrap();
        let id = state
            .registry
            .lock()
            .await
            .add(session(name, &dir(name), &link, was))
            .unwrap()
            .id;
        nido::launch::start(&paths, Launcher::Detached, &id, None).unwrap();
        assert!(alive_soon(&paths, &id).await);
        read_until(&dir(name).join("env.txt"), |e| e.contains("NIDO_SESSION")).await;
        let history = paths.history(&id);
        std::fs::remove_file(&history).unwrap();
        std::fs::create_dir_all(&history).unwrap();
        let (code, r) = call(
            addr,
            "POST",
            &path(&id),
            Some(json!({"on": !was, "force": true})),
        )
        .await;
        assert_eq!(code, 500, "{name}: {r}");
        assert!(
            r["error"].as_str().unwrap().contains("history"),
            "{name}: {r}"
        );
        assert!(!mark(id.clone()).await, "{name}");
    }
    // Los «no»: una que no es de Claude, la de consultas de la voz y una que no existe.
    std::fs::create_dir_all(paths.consultas()).unwrap();
    let (shell_only, consultas) = {
        let mut reg = state.registry.lock().await;
        let mut s = session("shell", &dir("par"), &link, true);
        s.claude = None;
        let a = reg.add(s).unwrap().id;
        let c = reg
            .add(session("consultas", &paths.consultas(), &link, false))
            .unwrap()
            .id;
        (a, c)
    };
    let r = call(addr, "POST", &path(&shell_only), Some(json!({"on": true}))).await;
    assert_eq!(
        error_of(&r),
        (400, "only a Claude session can be privileged")
    );
    // Quitarla, sí (aunque no sea de Claude).
    let (code, r) = call(addr, "POST", &path(&shell_only), Some(json!({"on": false}))).await;
    assert_eq!(code, 200, "{r}");
    assert!(!mark(shell_only.clone()).await);
    // De parte de una sesión (`X-Nido-Session`), nunca: ni sobre sí misma.
    for (who, target) in [(d, &normal), (n, &normal), (n, &director)] {
        let r = call_as(
            addr,
            Some(who),
            "POST",
            &path(target),
            Some(json!({"on": true})),
        )
        .await;
        assert_eq!(
            error_of(&r),
            (
                403,
                "only the user can change the privileged mark, from outside a nido session: the \
                 web, the app or a terminal that is not nido's"
            )
        );
    }
    assert!(!mark(normal.clone()).await);
    let r = call(addr, "POST", &path(&consultas), Some(json!({"on": true}))).await;
    assert_eq!(
        error_of(&r),
        (400, "the voice's queries session cannot be privileged")
    );
    let (code, _) = call(addr, "POST", &path("zzzz9999"), Some(json!({"on": true}))).await;
    assert_eq!(code, 404);
    // No es una herramienta del MCP.
    let (code, _) = tool(addr, d, "privilege", json!({"session": hija, "on": true})).await;
    assert_eq!(code, 404);
}
