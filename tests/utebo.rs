//! Las sesiones con utebo/ia por la API de un nido de prueba (en un directorio temporal) y un
//! servidor de utebo/ia de mentira: la clave (comprobarla, guardarla y quitarla, sin que salga en
//! ninguna respuesta ni en el registro), crear sesiones de utebo/ia y cambiarles el modelo.

// Como el resto de pruebas con el gestor: solo en Unix (Windows lo compila el CI).
#![cfg(unix)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nido::client::Api;
use nido::launch::{Launcher, Paths};
use nido::server::{self, AppState};
use serde_json::{Value, json};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const KEY: &str = "sk-utebo-prueba-0123456789";

/// Un `/v1/models` de mentira: con `KEY`, la lista; con otra clave, 401.
async fn fake_utebo() -> String {
    use axum::http::{HeaderMap, StatusCode};
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(|headers: HeaderMap| async move {
            if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(KEY) {
                return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": "no"})));
            }
            (
                StatusCode::OK,
                axum::Json(json!({"data": [
                    {"id": "coder", "display_name": "Coder"},
                    {"id": "deepseek", "display_name": "DeepSeek"},
                    {"id": "glm", "display_name": "GLM"},
                    {"id": "qwen3-embedding", "display_name": "Embeddings"},
                ]})),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

struct Nido {
    state: Arc<AppState>,
    addr: SocketAddr,
    home: PathBuf,
}

async fn nido(root: &Path) -> Nido {
    // Ni el `HOME` de verdad ni registrar el MCP en un Claude de verdad (con `NIDO_HOME`, no).
    unsafe { std::env::set_var("NIDO_HOME", root.join("nido")) };
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let paths = Paths {
        runtime: root.join("nido/run"),
        data: root.join("nido/data"),
        state: root.join("nido/state"),
        config: root.join("nido/config"),
        home: home.clone(),
        server: None,
    };
    let state = AppState::new(paths, Launcher::Detached, Some(TOKEN.into()), true).unwrap();
    state.utebo.set_base_url(&fake_utebo().await);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = server::router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Nido { state, addr, home }
}

/// Una petición a la API (en español), con el token.
async fn call(addr: SocketAddr, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let (method, path) = (method.to_owned(), path.to_owned());
    tokio::task::spawn_blocking(move || {
        Api {
            addr,
            token: Some(TOKEN.into()),
        }
        .request(&method, &path, body.as_ref())
        .unwrap()
    })
    .await
    .unwrap()
}

fn ids(v: &Value) -> Vec<&str> {
    v["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_key_is_checked_saved_and_removed() {
    let _limit = nido::watchdog::limit(Duration::from_secs(60));
    let tmp = tempfile::tempdir().unwrap();
    let n = nido(tmp.path()).await;
    // Sin clave: lo dice, con el modelo por defecto. Con `?machine=` (la web la enruta así), igual.
    for path in ["/api/v1/utebo", "/api/v1/utebo?machine=otro"] {
        let (code, v) = call(n.addr, "GET", path, None).await;
        assert_eq!(code, 200, "{v}");
        assert_eq!(
            v,
            json!({"key": false, "models": [{"id": "coder", "name": "coder"}]})
        );
    }
    // No parece una clave, o el servidor no la acepta: no se guarda, y el error no la repite.
    let (code, v) = call(
        n.addr,
        "PUT",
        "/api/v1/utebo/key",
        Some(json!({"key": "sk-ant-secreta"})),
    )
    .await;
    assert_eq!(code, 400);
    assert_eq!(v["error"], nido::utebo::BAD_FORMAT);
    let (code, v) = call(
        n.addr,
        "PUT",
        "/api/v1/utebo/key?machine=otro",
        Some(json!({"key": "sk-utebo-mala-secreta"})),
    )
    .await;
    assert_eq!(code, 400);
    assert_eq!(v["error"], nido::utebo::BAD_KEY);
    assert!(!v.to_string().contains("secreta"));
    let (code, v) = call(n.addr, "PUT", "/api/v1/utebo/key", Some(json!({"key": 5}))).await;
    assert_eq!(code, 400, "{v}");
    assert!(!n.state.utebo.has_key());

    // Buena: se guarda y vienen los modelos (sin los de embeddings).
    let (code, v) = call(
        n.addr,
        "PUT",
        "/api/v1/utebo/key",
        Some(json!({"key": format!(" {KEY}\n")})),
    )
    .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["key"], true);
    assert_eq!(ids(&v), ["coder", "deepseek", "glm"]);
    assert!(!v.to_string().contains(KEY));
    assert_eq!(n.state.utebo.key().as_deref(), Some(KEY));
    let (code, v) = call(n.addr, "GET", "/api/v1/utebo", None).await;
    assert_eq!(code, 200);
    assert_eq!(v["key"], true);
    assert_eq!(
        v["models"][1],
        json!({"id": "deepseek", "name": "DeepSeek"})
    );

    // Sin conexión con utebo/ia no se puede comprobar: no se cambia.
    n.state.utebo.set_base_url("http://127.0.0.1:9");
    let (code, v) = call(
        n.addr,
        "PUT",
        "/api/v1/utebo/key",
        Some(json!({"key": "sk-utebo-otra-secreta"})),
    )
    .await;
    assert_eq!(code, 502, "{v}");
    assert!(!v.to_string().contains("secreta"));
    assert_eq!(n.state.utebo.key().as_deref(), Some(KEY));

    // Quitarla.
    let (code, v) = call(n.addr, "DELETE", "/api/v1/utebo/key?machine=otro", None).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["key"], false);
    assert!(!n.state.utebo.has_key());
    let (_, v) = call(n.addr, "GET", "/api/v1/utebo", None).await;
    assert_eq!(v["key"], false);
    // La última lista conocida sigue.
    assert_eq!(ids(&v), ["coder", "deepseek", "glm"]);
    let _ = n.home;
}

#[tokio::test(flavor = "multi_thread")]
async fn utebo_sessions_are_created_and_change_model() {
    let _limit = nido::watchdog::limit(Duration::from_secs(60));
    let tmp = tempfile::tempdir().unwrap();
    let n = nido(tmp.path()).await;
    let cwd = tmp.path().join("proyecto");
    std::fs::create_dir_all(&cwd).unwrap();
    let new = |name: &str, provider: Value| json!({"name": name, "cwd": cwd, "start": false, "provider": provider});
    let glm = json!({"kind": "utebo", "model": "glm"});
    // Sin clave en este equipo, no.
    let (code, v) = call(
        n.addr,
        "POST",
        "/api/v1/sessions",
        Some(new("ia", glm.clone())),
    )
    .await;
    assert_eq!(code, 409, "{v}");
    assert_eq!(v["error"], nido::utebo::MISSING_KEY);
    assert!(n.state.registry.lock().await.sessions().is_empty());

    n.state.utebo.set_key(KEY, 1).unwrap();
    // Un modelo que no se puede escribir, o una orden que no es Claude: no.
    let bad = json!({"kind": "utebo", "model": "glm; ls"});
    let (code, _) = call(n.addr, "POST", "/api/v1/sessions", Some(new("ia", bad))).await;
    assert_eq!(code, 400);
    let mut with_command = new("ia", glm.clone());
    with_command["command"] = json!(["bash"]);
    let (code, _) = call(n.addr, "POST", "/api/v1/sessions", Some(with_command)).await;
    assert_eq!(code, 400);

    let (code, v) = call(
        n.addr,
        "POST",
        "/api/v1/sessions",
        Some(new("ia", glm.clone())),
    )
    .await;
    assert_eq!(code, 201, "{v}");
    assert_eq!(v["provider"], glm);
    let dir = nido::utebo::config_dir(&n.home);
    assert_eq!(v["claude"]["config_dir"], json!(dir));
    assert_eq!(v["argv"][0], "claude");
    let id = v["id"].as_str().unwrap().to_owned();
    // Sin modelo, `coder`.
    let (code, v) = call(
        n.addr,
        "POST",
        "/api/v1/sessions",
        Some(new("ia2", json!({"kind": "utebo"}))),
    )
    .await;
    assert_eq!(code, 201, "{v}");
    assert_eq!(v["provider"]["model"], "coder");

    // En la lista, con su marca (y una de Claude, sin ella).
    let (code, v) = call(
        n.addr,
        "POST",
        "/api/v1/sessions",
        Some(json!({"name": "normal", "cwd": cwd, "start": false})),
    )
    .await;
    assert_eq!(code, 201, "{v}");
    assert!(v.get("provider").is_none(), "{v}");
    let (code, list) = call(n.addr, "GET", "/api/v1/sessions", None).await;
    assert_eq!(code, 200);
    let view = |list: &Value, name: &str| -> Value {
        list.as_array()
            .or_else(|| list["sessions"].as_array())
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .cloned()
            .unwrap()
    };
    assert_eq!(view(&list, "ia")["provider"], glm);
    assert!(view(&list, "normal").get("provider").is_none());

    // Cambiar el modelo con la sesión parada: solo se guarda (para el próximo arranque).
    let (code, v) = call(
        n.addr,
        "POST",
        &format!("/api/v1/sessions/{id}/model"),
        Some(json!({"model": "deepseek"})),
    )
    .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v, json!({"ok": true, "model": "deepseek"}));
    let (_, list) = call(n.addr, "GET", "/api/v1/sessions", None).await;
    assert_eq!(
        view(&list, "ia")["provider"],
        json!({"kind": "utebo", "model": "deepseek"})
    );
    // Uno que utebo/ia no tiene (o uno de Claude), no.
    for bad in ["opus", "qwen3-embedding", "a b"] {
        let (code, v) = call(
            n.addr,
            "POST",
            &format!("/api/v1/sessions/{id}/model"),
            Some(json!({"model": bad})),
        )
        .await;
        assert_eq!(code, 400, "{bad}: {v}");
    }

    // Arrancarla sin clave: no, y dice por qué.
    n.state.utebo.delete_key(u64::MAX / 2).unwrap();
    let (code, v) = call(
        n.addr,
        "POST",
        &format!("/api/v1/sessions/{id}/start"),
        None,
    )
    .await;
    assert_eq!(code, 409, "{v}");
    assert_eq!(v["error"], nido::utebo::MISSING_KEY);

    // La clave no está en el registro.
    let reg = std::fs::read_to_string(n.state.paths.registry()).unwrap();
    assert!(!reg.contains(KEY));
    assert!(reg.contains("\"provider\""));
}
