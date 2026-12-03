//! El gestor de punta a punta: guardianes de verdad (el binario nido), sin systemd, en un
//! directorio temporal.

// Con bash, sockets Unix y señales: solo en Unix.
#![cfg(unix)]

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use nido::client::Api;
use nido::launch::{Launcher, Paths};
use nido::server::{self, AppState};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

async fn call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let (method, path) = (method.to_owned(), path.to_owned());
    tokio::task::spawn_blocking(move || {
        let api = Api {
            addr,
            token: Some(TOKEN.into()),
        };
        api.request(&method, &path, body.as_ref()).unwrap()
    })
    .await
    .unwrap()
}

/// Una petición GET a mano, con estas cabeceras; devuelve la respuesta entera.
async fn raw_get(addr: SocketAddr, path: &str, headers: &[&str]) -> String {
    use std::io::{Read, Write};
    let mut req = format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\n");
    for h in headers {
        req.push_str(&format!("{h}\r\n"));
    }
    req.push_str("\r\n");
    tokio::task::spawn_blocking(move || {
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    })
    .await
    .unwrap()
}

async fn wait_for(mut cond: impl AsyncFnMut() -> bool) -> bool {
    for _ in 0..100 {
        if cond().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

async fn alive(addr: SocketAddr, name: &str) -> Option<bool> {
    let (_, list) = call(addr, "GET", "/api/v1/sessions", None).await;
    list.as_array()?
        .iter()
        .find(|s| s["name"] == name)
        .map(|s| s["alive"] == true)
}

async fn autostart(addr: SocketAddr, name: &str) -> Option<bool> {
    let (_, list) = call(addr, "GET", "/api/v1/sessions", None).await;
    list.as_array()?
        .iter()
        .find(|s| s["name"] == name)
        .map(|s| s["autostart"] == true)
}

async fn set_autostart(addr: SocketAddr, id: &str, on: bool) {
    let (code, body) = call(
        addr,
        "PATCH",
        &format!("/api/v1/sessions/{id}"),
        Some(serde_json::json!({"autostart": on})),
    )
    .await;
    assert_eq!(code, 200, "{body}");
}

async fn history(addr: SocketAddr, id: &str, all: bool) -> String {
    let (code, body) = call(
        addr,
        "GET",
        &format!("/api/v1/sessions/{id}/history?all={all}"),
        None,
    )
    .await;
    assert_eq!(code, 200);
    body.as_str().unwrap_or_default().to_owned()
}

/// Al acabar (también si la prueba falla), mata los guardianes que queden.
struct KillHolders(std::path::PathBuf);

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

#[tokio::test(flavor = "multi_thread")]
async fn sessions_end_to_end() {
    let _limit = nido::watchdog::limit(std::time::Duration::from_secs(120));
    let tmp = tempfile::tempdir().unwrap();
    let _cleanup = KillHolders(tmp.path().join("run"));
    // El guardián (otro proceso) lee las mismas rutas por NIDO_HOME.
    unsafe {
        std::env::set_var("NIDO_HOME", tmp.path());
        std::env::set_var("NIDO_EXE", env!("CARGO_BIN_EXE_nido"));
    }
    let paths = Paths::from_env();
    let state = AppState::new(paths.clone(), Launcher::Detached, Some(TOKEN.into()), true).unwrap();
    server::spawn_scanner(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let app = server::router(state).into_make_service_with_connect_info::<SocketAddr>();
        axum::serve(listener, app).await.unwrap()
    });

    // Crear una sesión con bash.
    let body = serde_json::json!({
        "name": "prueba", "cwd": tmp.path(), "command": ["bash", "--norc", "--noprofile"],
    });
    let (code, created) = call(addr, "POST", "/api/v1/sessions", Some(body)).await;
    assert_eq!(code, 201, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(alive(addr, "prueba").await, Some(true));
    let (code, _) = call(
        addr,
        "POST",
        "/api/v1/sessions",
        Some(serde_json::json!({"name": "prueba", "command": ["true"]})),
    )
    .await;
    assert_eq!(code, 400, "nombre repetido");

    // Los mensajes salen en inglés salvo que la petición prefiera español (la CLI lo pide).
    let (_, e) = call(addr, "GET", "/api/v1/sessions/nadie/chat", None).await;
    assert_eq!(e["error"], "no hay ninguna sesión \"nadie\"");
    let bearer = format!("Authorization: Bearer {TOKEN}");
    let en = raw_get(addr, "/api/v1/sessions/nadie/chat", &[&bearer]).await;
    assert!(
        en.ends_with(r#"{"error":"there is no session \"nadie\""}"#),
        "{en}"
    );
    let es = raw_get(
        addr,
        "/api/v1/sessions/nadie/chat",
        &[&bearer, "Accept-Language: es-ES,es;q=0.9"],
    )
    .await;
    assert!(
        es.ends_with(r#"{"error":"no hay ninguna sesión \"nadie\""}"#),
        "{es}"
    );
    let fr = raw_get(addr, "/api/v1/sessions", &["Accept-Language: fr"]).await;
    assert!(
        fr.ends_with(r#"{"error":"the token is missing or not valid"}"#),
        "{fr}"
    );

    // Terminal por WebSocket.
    let url = format!("ws://{addr}/api/v1/sessions/{id}/term?role=driver&cols=80&rows=24");
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws.send(Message::Binary("echo hola-$((40+2))\r".into()))
        .await
        .unwrap();
    let mut seen = String::new();
    let ok = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Binary(b) = msg {
                seen.push_str(&String::from_utf8_lossy(&b));
                if seen.contains("hola-42") {
                    return true;
                }
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(ok, "la terminal no devolvió la salida: {seen:?}");

    // En vivo: sin preguntar, llega la pantalla en cuanto cambia (y el chat, vacío: no es Claude).
    let url = format!("ws://{addr}/api/v1/sessions/{id}/live");
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let (mut live, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    // Con un pie como el de Claude debajo: el modo de permisos va en la pantalla.
    ws.send(Message::Binary(
        "echo en-vivo-$((6*7)); printf '──────\\n❯\\n──────\\n  ⏸ plan mode on\\n'\r".into(),
    ))
    .await
    .unwrap();
    let (mut chat_ok, mut screen_ok) = (false, false);
    let got = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(msg)) = live.next().await {
            if let Message::Text(t) = msg {
                let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
                match v["type"].as_str() {
                    Some("chat") => chat_ok = v["session_id"].is_null(),
                    Some("screen") => {
                        assert!(v.get("mode").is_some(), "{v}");
                        // Sin Claude, nunca hay cola.
                        assert_eq!(v["queued"], serde_json::json!([]), "{v}");
                        screen_ok |= v["text"].as_str().unwrap_or("").contains("en-vivo-42")
                            && v["mode"] == "plan"
                    }
                    _ => {}
                }
                if chat_ok && screen_ok {
                    return true;
                }
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        got,
        "el WebSocket en vivo no mandó chat y pantalla (chat={chat_ok}, pantalla={screen_ok})"
    );
    drop(live);
    drop(ws);
    assert!(history(addr, &id, true).await.contains("hola-42"));
    // Solo la pantalla (la franja en vivo de la vista chat).
    let (code, screen) = call(
        addr,
        "GET",
        &format!("/api/v1/sessions/{id}/history?screen=true"),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert!(screen.as_str().unwrap_or_default().contains("hola-42"));
    // Sin Claude no hay chat.
    let (code, _) = call(addr, "GET", &format!("/api/v1/sessions/{id}/chat"), None).await;
    assert_eq!(code, 404);

    // Reiniciar: vuelve a estar viva y el historial sigue, con su marca.
    let (code, _) = call(
        addr,
        "POST",
        &format!("/api/v1/sessions/{id}/restart"),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(alive(addr, "prueba").await, Some(true));
    let all = history(addr, &id, true).await;
    assert!(
        all.contains("hola-42") && all.contains("\u{1}restart "),
        "{all:?}"
    );

    // Parar: queda registrada, parada, y su historial se lee del disco.
    let (code, _) = call(addr, "POST", &format!("/api/v1/sessions/{id}/stop"), None).await;
    assert_eq!(code, 200);
    assert!(wait_for(async || alive(addr, "prueba").await == Some(false)).await);
    assert!(history(addr, &id, true).await.contains("hola-42"));

    // Si el guardián se muere al arrancar, se dice por qué (antes: un «ok» y la sesión parada), y
    // no vuelve a intentarlo sola con el equipo. Un fallo rápido: el historial es una carpeta.
    {
        set_autostart(addr, &id, true).await;
        assert_eq!(autostart(addr, "prueba").await, Some(true));
        let hist = paths.session_state(&id).join("history.ans");
        let saved = hist.with_extension("bak");
        std::fs::rename(&hist, &saved).unwrap();
        std::fs::create_dir(&hist).unwrap();
        let (code, body) = call(addr, "POST", &format!("/api/v1/sessions/{id}/start"), None).await;
        assert_eq!(code, 500, "{body}");
        let err = body["error"].as_str().unwrap_or_default();
        let want = format!(
            "la sesión no arrancó: no se pudo abrir el historial {}: ",
            hist.display()
        );
        assert!(err.starts_with(&want), "{err}");
        assert_eq!(alive(addr, "prueba").await, Some(false));
        assert_eq!(autostart(addr, "prueba").await, Some(false));
        std::fs::remove_dir(&hist).unwrap();
        std::fs::rename(&saved, &hist).unwrap();
    }

    // Con un historial grande que falla al final (se lee entero y no se puede seguir escribiendo):
    // mientras lo lee, el socket ya contesta, y no por eso está arrancada. Lo normal es que falle
    // antes de `ALIVE_WAIT` (500); en una máquina lenta puede contestar antes (200, o 504 sin
    // socket) y lo ve luego la vigilancia en segundo plano: en todo caso acaba parada y sin
    // autoarranque. Como root se puede escribir igual: no falla.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("como root, el historial de solo lectura no falla: se salta esa parte");
    } else {
        use std::os::unix::fs::PermissionsExt;
        set_autostart(addr, &id, true).await;
        let hist = paths.session_state(&id).join("history.ans");
        let saved = std::fs::read(&hist).unwrap();
        let line = format!("{}\n", "─".repeat(100));
        std::fs::write(&hist, line.repeat(40_000)).unwrap();
        std::fs::set_permissions(&hist, std::fs::Permissions::from_mode(0o444)).unwrap();
        let (code, body) = call(addr, "POST", &format!("/api/v1/sessions/{id}/start"), None).await;
        match code {
            500 => {
                let err = body["error"].as_str().unwrap_or_default();
                assert!(err.starts_with("la sesión no arrancó: "), "{err}");
            }
            200 | 504 => eprintln!("el historial grande tardó: {code} {body}"),
            _ => panic!("{code} {body}"),
        }
        let mut stopped = false;
        for _ in 0..3 {
            if wait_for(async || {
                alive(addr, "prueba").await == Some(false)
                    && autostart(addr, "prueba").await == Some(false)
            })
            .await
            {
                stopped = true;
                break;
            }
        }
        assert!(stopped, "sigue en marcha o con autoarranque");
        std::fs::set_permissions(&hist, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&hist, saved).unwrap();
    }

    // Un guardián que no llega a contestar a tiempo (aquí, ni es un guardián: duerme): 504, y el
    // autoarranque como estaba (antes, «ok» y autoarranque).
    {
        use std::os::unix::fs::PermissionsExt;
        set_autostart(addr, &id, true).await;
        let fake = tmp.path().join("dormilon.sh");
        std::fs::write(&fake, "#!/bin/sh\nexec sleep 5\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        unsafe { std::env::set_var("NIDO_EXE", &fake) };
        let (code, body) = call(addr, "POST", &format!("/api/v1/sessions/{id}/start"), None).await;
        unsafe { std::env::set_var("NIDO_EXE", env!("CARGO_BIN_EXE_nido")) };
        assert_eq!(code, 504, "{body}");
        assert_eq!(body["error"], "la sesión no llegó a arrancar");
        assert_eq!(alive(addr, "prueba").await, Some(false));
        assert_eq!(autostart(addr, "prueba").await, Some(true));
    }

    // Dos arranques a la vez (un doble clic, la web y la app): los dos bien, y la sesión en
    // marcha y con autoarranque (antes, el segundo guardián perdía y lo quitaba).
    {
        let path = format!("/api/v1/sessions/{id}/start");
        let ((c1, b1), (c2, b2)) = tokio::join!(
            call(addr, "POST", &path, None),
            call(addr, "POST", &path, None)
        );
        assert_eq!((c1, c2), (200, 200), "{b1} {b2}");
        assert_eq!(alive(addr, "prueba").await, Some(true));
        assert_eq!(autostart(addr, "prueba").await, Some(true));
        // Y sigue así: nada que llegue tarde la da por muerta.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(alive(addr, "prueba").await, Some(true));
        assert_eq!(autostart(addr, "prueba").await, Some(true));
    }

    // Reiniciar cuando el guardián de antes no se va (aquí, porque su pidfile dice otro
    // proceso y no se le manda nada): error, sin lanzar otro, y la sesión sigue como estaba.
    {
        let pidfile = paths.pidfile(&id);
        let real = std::fs::read_to_string(&pidfile).unwrap();
        // Uno nuestro, que `KillHolders` puede matar sin daño si la prueba falla.
        let mut other = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        std::fs::write(&pidfile, other.id().to_string()).unwrap();
        let (code, body) = call(
            addr,
            "POST",
            &format!("/api/v1/sessions/{id}/restart"),
            None,
        )
        .await;
        std::fs::write(&pidfile, &real).unwrap();
        let _ = other.kill();
        let _ = other.wait();
        assert_eq!(code, 500, "{body}");
        assert_eq!(
            body["error"],
            "no se pudo parar: su guardián sigue en marcha"
        );
        assert_eq!(alive(addr, "prueba").await, Some(true));
        assert_eq!(autostart(addr, "prueba").await, Some(true));
    }

    // El programa de la sesión no ve la contraseña del arranque (es del guardián y del gestor).
    {
        let out = tmp.path().join("launch.txt");
        let script = format!("echo \"${{NIDO_LAUNCH-none}}\" > '{}'", out.display());
        let body = serde_json::json!({
            "name": "eco", "cwd": tmp.path(), "command": ["sh", "-c", script], "start": false,
        });
        let (code, created) = call(addr, "POST", "/api/v1/sessions", Some(body)).await;
        assert_eq!(code, 201, "{created}");
        let eco = created["id"].as_str().unwrap().to_owned();
        let (code, body) = call(addr, "POST", &format!("/api/v1/sessions/{eco}/start"), None).await;
        assert_eq!(code, 200, "{body}");
        assert!(wait_for(async || out.exists()).await);
        assert!(
            wait_for(async || std::fs::read_to_string(&out).unwrap_or_default() == "none\n").await,
            "{:?}",
            std::fs::read_to_string(&out)
        );
        let (code, _) = call(addr, "DELETE", &format!("/api/v1/sessions/{eco}"), None).await;
        assert_eq!(code, 200);
    }

    // Arrancar otra vez y borrar: se para y desaparece, también su estado.
    let (code, _) = call(addr, "POST", &format!("/api/v1/sessions/{id}/start"), None).await;
    assert_eq!(code, 200);
    assert_eq!(alive(addr, "prueba").await, Some(true));
    let (code, _) = call(addr, "DELETE", &format!("/api/v1/sessions/{id}"), None).await;
    assert_eq!(code, 200);
    assert_eq!(alive(addr, "prueba").await, None);
    assert!(!paths.session_state(&id).exists());
    assert!(!paths.socket(&id).exists());
    // Ningún guardián vivo.
    let leftover = std::fs::read_dir(&paths.runtime)
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "pid"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(leftover, 0, "quedó algún guardián");
}
