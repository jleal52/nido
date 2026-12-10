//! Esperar a que haya cupo (`wait_quota`) contra un nido de verdad, en un directorio temporal y
//! sin hub. La cuenta activa y las sesiones se simulan (`quota_wait::step` con su cupo y sus
//! fotos): no hace falta ningún Claude ni ninguna cuenta.

#![cfg(unix)]

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nido::accounts::Quota;
use nido::client::Api;
use nido::launch::{Launcher, Paths};
use nido::quota_wait::{self, Wait};
use nido::registry::{ClaudeLink, Session};
use nido::server::{self, AppState};
use nido::subscriptions::Snap;
use serde_json::{Value, json};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

async fn tool(addr: SocketAddr, caller: &str, name: &str, args: Value) -> (u16, Value) {
    let (caller, path) = (caller.to_owned(), format!("/api/v1/mcp/{name}"));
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

async fn serve(state: Arc<AppState>) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let app = server::router(state).into_make_service_with_connect_info::<SocketAddr>();
        axum::serve(listener, app).await.unwrap()
    });
    addr
}

fn session(name: &str, cwd: &Path, claude: Option<ClaudeLink>) -> Session {
    Session {
        id: nido::registry::new_id(),
        name: name.into(),
        cwd: cwd.to_owned(),
        argv: vec!["true".into()],
        env: vec![],
        autostart: false,
        created: 0,
        claude,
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

fn claude(id: &str, config: Option<&Path>, account: Option<&str>) -> Option<ClaudeLink> {
    Some(ClaudeLink {
        session_id: id.into(),
        config_dir: config.map(Path::to_owned),
        account: account.map(str::to_owned),
        inside_shell: false,
    })
}

fn snap(id: &str, alive: bool, status: Option<&str>, finished: u64) -> Snap {
    Snap {
        id: id.into(),
        name: "obra".into(),
        alive,
        running: status.is_some(),
        status: status.map(str::to_owned),
        finished,
    }
}

/// La cuenta `number` medida a `measured_s` (s), con lo más gastado y cuándo se reinicia (s).
fn quota(
    number: u32,
    room: Option<bool>,
    measured_s: u64,
    used: Option<f64>,
    resets_s: u64,
) -> Quota {
    Quota {
        number,
        alias: None,
        room,
        measured_at: Some(measured_s),
        used,
        resets_at: used.map(|_| resets_s as f64),
    }
}

fn append(path: &Path, lines: &[Value]) {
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

/// Los avisos de nido en la bandeja de `id`: (evento, texto).
fn notices(st: &AppState, id: &str) -> Vec<(String, String)> {
    st.inbox
        .pending(id)
        .into_iter()
        .filter(|m| m.from == "nido")
        .map(|m| (m.notice.expect("aviso").event, m.text))
        .collect()
}

async fn ids(st: &AppState) -> HashSet<String> {
    let reg = st.registry.lock().await;
    reg.sessions().iter().map(|s| s.id.clone()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn wait_quota_wakes_a_session_once() {
    let _limit = nido::watchdog::limit(Duration::from_secs(120));
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("aqui");
    let paths = Paths {
        runtime: root.join("run"),
        data: root.join("data"),
        state: root.join("state"),
        config: root.join("config"),
        home: tmp.path().join("home"),
        server: None,
    };
    let st = AppState::new(paths, Launcher::Detached, Some(TOKEN.into()), true).unwrap();
    let addr = serve(st.clone()).await;
    let (obra, otra) = {
        let mut reg = st.registry.lock().await;
        let obra = reg.add(session("obra", tmp.path(), claude("c1", None, None)));
        let otra = reg.add(session("otra", tmp.path(), claude("c2", None, None)));
        (obra.unwrap().id, otra.unwrap().id)
    };
    let now_s = nido::oauth::now_ms() / 1000;
    let since = (now_s - 5) * 1000;

    // Al límite al apuntarla; aún en el turno en el que la llamó.
    // Al límite al apuntarla, con la ventana a punto de reiniciarse.
    let full = quota(1, Some(false), now_s - 5, Some(100.0), now_s - 2);
    st.quota_waits.put(Wait::new(
        &obra,
        Some("sigue con el paso 3"),
        since,
        Some(&full),
    ));
    let all = ids(&st).await;
    // Una medida de después del reinicio, con cupo.
    let room = quota(1, Some(true), now_s, Some(10.0), now_s + 18000);
    quota_wait::step(
        &st,
        &[snap(&obra, true, Some("busy"), 10)],
        &all,
        Some(&room),
    )
    .await;
    assert!(
        notices(&st, &obra).is_empty(),
        "aún trabaja: no se la despierta"
    );
    assert!(st.quota_waits.get(&obra).is_some());
    // Se para (el proceso): con cupo, a su bandeja (se le entrega al arrancar), una vez.
    let stopped = [snap(&obra, false, None, 11)];
    quota_wait::step(&st, &stopped, &all, Some(&room)).await;
    let got = notices(&st, &obra);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, "quota_available");
    assert_eq!(
        got[0].1,
        "[nido] Usage is available again (account 1): continue with what you were doing. This \
         answers your own earlier wait_quota call. Your note from then: sigue con el paso 3"
    );
    assert_eq!(st.quota_waits.get(&obra), None, "un solo aviso");
    quota_wait::step(&st, &stopped, &all, Some(&room)).await;
    assert_eq!(notices(&st, &obra).len(), 1);
    // Se para otra vez al 95 % (con cupo según el cambio automático): con el mismo uso, ni a los
    // 10 min ni después; solo tras el reinicio de esa ventana.
    let at95 = |at: u64| quota(1, Some(true), at, Some(95.0), now_s + 3600);
    st.quota_waits
        .put(Wait::new(&obra, None, now_s * 1000, Some(&at95(now_s))));
    for at in [now_s + 600, now_s + 1200, now_s + 3599] {
        quota_wait::step(&st, &stopped, &all, Some(&at95(at))).await;
    }
    assert_eq!(
        notices(&st, &obra).len(),
        1,
        "no se la despierta para volver a pararse"
    );
    let after = quota(1, Some(true), now_s + 3660, Some(4.0), now_s + 21600);
    quota_wait::step(&st, &stopped, &all, Some(&after)).await;
    assert_eq!(notices(&st, &obra).len(), 2);
    assert_eq!(st.quota_waits.get(&obra), None);

    // Viva, sin channel y recién arrancada (aún puede tenerlo): se espera a la vuelta siguiente.
    st.quota_waits
        .put(Wait::new(&otra, None, since, Some(&full)));
    let alive = [snap(&otra, true, Some("idle"), 0)];
    quota_wait::step(&st, &alive, &all, Some(&room)).await;
    assert!(notices(&st, &otra).is_empty());
    let w = st.quota_waits.get(&otra).expect("sigue esperando");
    assert!(w.used == Some(100.0) && w.stopped());
    // Sin saber el cupo, o sin él, nada.
    quota_wait::step(&st, &alive, &all, None).await;
    quota_wait::step(&st, &alive, &all, Some(&quota(1, None, now_s, None, 0))).await;
    assert!(st.quota_waits.get(&otra).is_some());
    // Trabaja otra vez: según qué empezó el turno (su transcripción). Un mensaje de otra
    // sesión o un aviso de nido, contestar una pregunta o su propio trabajo sin cupo no la
    // olvidan; que el usuario le escriba, sí.
    let projects = tmp
        .path()
        .join("home")
        .join(".claude")
        .join("projects")
        .join("-x");
    std::fs::create_dir_all(&projects).unwrap();
    let transcript = projects.join("c2.jsonl");
    let stamp = nido::subscriptions::time(nido::oauth::now_ms());
    let said = json!({"type": "assistant", "timestamp": stamp,
        "message": {"content": [{"type": "text", "text": "hecho"}]}});
    let turns = [
        json!({"type": "user", "isMeta": true, "origin": {"kind": "channel"}, "timestamp": stamp,
            "message": {"content": "<channel source=\"nido\" from=\"padre\">hola</channel>"}}),
        json!({"type": "user", "isMeta": true, "origin": {"kind": "channel"}, "timestamp": stamp,
            "message": {"content": "<channel source=\"nido\" from=\"nido\" \
                event=\"turn_done\">aviso</channel>"}}),
        json!({"type": "user", "timestamp": stamp, "message": {"content": [{"type": "tool_result",
            "tool_use_id": "t1", "content": "Sí"}]}}),
        json!({"type": "user", "origin": {"kind": "task-notification"}, "timestamp": stamp,
            "message": {"content": "<task-notification>listo</task-notification>"}}),
    ];
    for (i, t) in turns.iter().enumerate() {
        append(&transcript, &[t.clone(), said.clone()]);
        let f = 10 + i as u64;
        quota_wait::step(
            &st,
            &[snap(&otra, true, Some("busy"), f - 1)],
            &all,
            Some(&full),
        )
        .await;
        quota_wait::step(
            &st,
            &[snap(&otra, true, Some("idle"), f)],
            &all,
            Some(&full),
        )
        .await;
        assert!(st.quota_waits.get(&otra).is_some(), "turno {i}: {t}");
    }
    append(
        &transcript,
        &[
            json!({"type": "user", "promptSource": "typed", "origin": {"kind": "human"},
                "timestamp": stamp, "message": {"content": "sigue, que ya hay uso"}}),
            said.clone(),
        ],
    );
    quota_wait::step(
        &st,
        &[snap(&otra, true, Some("idle"), 20)],
        &all,
        Some(&full),
    )
    .await;
    assert_eq!(st.quota_waits.get(&otra), None, "se lo dijo el usuario");
    assert!(notices(&st, &otra).is_empty());
    // Su propio trabajo con cupo, acabando bien: también.
    st.quota_waits
        .put(Wait::new(&otra, None, since, Some(&full)));
    quota_wait::step(
        &st,
        &[snap(&otra, true, Some("busy"), 20)],
        &all,
        Some(&full),
    )
    .await;
    quota_wait::step(
        &st,
        &[snap(&otra, true, Some("idle"), 21)],
        &all,
        Some(&full),
    )
    .await;
    assert!(
        st.quota_waits.get(&otra).is_some(),
        "la de antes no cuenta: es la línea base"
    );
    std::fs::write(&transcript, "").unwrap();
    append(&transcript, &[turns[3].clone(), said.clone()]);
    let low = quota(1, Some(true), now_s - 5, Some(40.0), now_s + 3600);
    quota_wait::step(
        &st,
        &[snap(&otra, true, Some("idle"), 22)],
        &all,
        Some(&low),
    )
    .await;
    assert_eq!(st.quota_waits.get(&otra), None);

    // Tras un cambio de cuenta, una parada por el límite la retoma `resume_limited`: se le deja
    // sin escribirle (no le llegan dos «continúa»), y la olvida al retomarla. Si no la retoma
    // (la cuenta cambió fuera de nido, o no pudo), pasado `HANDOFF_MS` se la despierta. Sin
    // cambio de cuenta, se la despierta.
    std::fs::write(
        &transcript,
        format!(
            "{}\n",
            json!({"type": "assistant", "error": "rate_limit", "isApiErrorMessage": true,
                "timestamp": stamp, "message": {"model": "<synthetic>", "content": [{"type": "text",
                "text": "You've hit your limit · resets 3pm (Europe/Madrid)"}]}})
        ),
    )
    .unwrap();
    let parada = [snap(&otra, false, None, 22)];
    st.quota_waits
        .put(Wait::new(&otra, None, since, Some(&full)));
    let other = quota(2, Some(true), now_s, Some(10.0), now_s + 18000);
    quota_wait::step(&st, &parada, &all, Some(&other)).await;
    let handed = st.quota_waits.get(&otra).and_then(|w| w.handed);
    assert!(handed.is_some(), "se le deja a resume_limited");
    assert!(notices(&st, &otra).is_empty());
    quota_wait::step(&st, &parada, &all, Some(&other)).await;
    assert_eq!(st.quota_waits.get(&otra).and_then(|w| w.handed), handed);
    assert!(
        notices(&st, &otra).is_empty(),
        "mientras, no se la despierta"
    );
    // La retoma `resume_limited`: la olvida.
    st.quota_waits.forget(&otra);
    quota_wait::step(&st, &parada, &all, Some(&other)).await;
    assert!(notices(&st, &otra).is_empty());
    // No la retoma nadie: pasado el plazo, se la despierta aunque se parase por el límite.
    st.quota_waits.put(Wait {
        handed: Some(nido::oauth::now_ms() - quota_wait::HANDOFF_MS - 1),
        ..Wait::new(&otra, None, since, Some(&full))
    });
    quota_wait::step(&st, &parada, &all, Some(&other)).await;
    assert_eq!(st.quota_waits.get(&otra), None);
    assert_eq!(notices(&st, &otra).len(), 1);
    st.quota_waits
        .put(Wait::new(&otra, None, since, Some(&full)));
    quota_wait::step(&st, &parada, &all, Some(&room)).await;
    assert_eq!(st.quota_waits.get(&otra), None);
    let got = st.inbox.pending(&otra);
    assert_eq!(got.len(), 2, "la de pasado el plazo y esta");
    let n = got[1].notice.clone().unwrap();
    assert_eq!(n.session, format!("{}/{otra}", got[1].machine));
    assert!(!got[1].machine.is_empty());

    // Una sesión borrada: se olvida la suya.
    st.quota_waits.put(Wait::new("borrada", None, since, None));
    quota_wait::step(&st, &[], &all, Some(&room)).await;
    assert_eq!(st.quota_waits.get("borrada"), None);

    // La herramienta: la sesión que llama, con la cuenta por defecto (sin perfil, o el de
    // `~/.claude`), y con su nota; llamarla otra vez la reemplaza.
    let (code, v) = tool(addr, &obra, "wait_quota", json!({"note": "paso 4"})).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["status"], "waiting");
    assert_eq!(
        v["note"],
        "noted: nido will wake you once, with a message of its own (or by typing «continúa»), \
         when this machine's Claude account has usage again; you can stop now"
    );
    let (code, _) = tool(addr, &obra, "wait_quota", json!({"note": "paso 5"})).await;
    assert_eq!(code, 200);
    let w = st.quota_waits.get(&obra).unwrap();
    assert_eq!(w.note.as_deref(), Some("paso 5"));
    assert!(w.since > since);
    assert_eq!(st.quota_waits.all().len(), 1);
    let (code, _) = tool(addr, &otra, "wait_quota", json!({})).await;
    assert_eq!(code, 200);
    assert_eq!(st.quota_waits.get(&otra).unwrap().note, None);
    let home_claude = tmp.path().join("home").join(".claude");
    let (perfil, cuenta, propia, ia) = {
        let mut reg = st.registry.lock().await;
        let perfil = reg.add(session(
            "perfil",
            tmp.path(),
            claude("c3", Some(&tmp.path().join("otro")), None),
        ));
        let cuenta = reg.add(session("cuenta", tmp.path(), claude("c4", None, Some("2"))));
        let propia = reg.add(session(
            "propia",
            tmp.path(),
            claude("c5", Some(&home_claude), None),
        ));
        // Una de utebo/ia, por su marca (aunque su perfil fuera el de siempre).
        let mut utebo = session("ia", tmp.path(), claude("c6", None, None));
        utebo.provider = Some(nido::utebo::Provider::Utebo {
            model: "glm".into(),
        });
        let ia = reg.add(utebo);
        (
            perfil.unwrap().id,
            cuenta.unwrap().id,
            propia.unwrap().id,
            ia.unwrap().id,
        )
    };
    let (code, _) = tool(addr, &propia, "wait_quota", json!({})).await;
    assert_eq!(code, 200, "el perfil de ~/.claude es el de por defecto");
    // Lo que no vale: otra configuración de Claude o utebo/ia, argumentos de más, sin sesión.
    for id in [&perfil, &cuenta, &ia] {
        let (code, v) = tool(addr, id, "wait_quota", json!({})).await;
        assert_eq!(code, 409, "{v}");
        assert_eq!(
            v["error"],
            "does not apply: this session does not use this machine's default Claude account, \
             which is the one nido measures and switches"
        );
        assert_eq!(st.quota_waits.get(id), None);
    }
    let (code, _) = tool(addr, &obra, "wait_quota", json!({"nota": "x"})).await;
    assert_eq!(code, 400);
    let (code, _) = tool(addr, "nadie", "wait_quota", json!({})).await;
    assert!(code == 403 || code == 404, "{code}");
}
