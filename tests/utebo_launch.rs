//! Arrancar una sesión de utebo/ia de punta a punta, con el guardián de verdad (`nido holder`) en
//! un directorio temporal, una «shell» de login falsa y un `claude` falso que apuntan lo que
//! reciben: la clave no pasa por la shell ni por ninguna orden (`/proc/<pid>/cmdline`); la pone
//! `nido utebo-exec` en el entorno de Claude. Sin ella no arranca y se dice por qué. Luego con bash
//! de verdad y un perfil que pone lo suyo: lo de utebo/ia gana. Y al cambiar a un modelo con otra
//! ventana de contexto, la sesión se reinicia con el entorno nuevo. Si la clave se va antes de
//! llegar a Claude, la sesión queda esperándola como si el guardián no hubiera arrancado.

// Con sh y /proc: solo en Linux.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nido::launch::{self, Launcher, Paths};
use nido::registry::{ClaudeLink, Session};
use nido::server::{self, AppState};
use serde_json::{Value, json};

const KEY: &str = "sk-utebo-de-punta-a-punta-0123";
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// Al acabar (también si la prueba falla), mata los guardianes que queden.
struct KillHolders(PathBuf);

impl Drop for KillHolders {
    fn drop(&mut self) {
        for e in std::fs::read_dir(&self.0).into_iter().flatten().flatten() {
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

async fn wait_file(path: &Path) -> bool {
    for _ in 0..100 {
        if std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_default()
}

/// El entorno que apuntó el `claude` falso.
fn claude_env(cwd: &Path) -> HashMap<String, String> {
    read(cwd, "env")
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn executable(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

async fn stopped(paths: &Paths, id: &str) {
    launch::stop(paths, Launcher::Detached, id).unwrap();
    for _ in 0..100 {
        if !launch::is_alive(paths, id) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_key_goes_only_in_the_environment() {
    let _limit = nido::watchdog::limit(Duration::from_secs(90));
    let tmp = tempfile::tempdir().unwrap();
    let _cleanup = KillHolders(tmp.path().join("nido/run"));
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // La «shell» de login: apunta su orden (la de /proc, como la vería cualquiera) y su entorno, y
    // lanza lo que le dan (sin `export` ni nada: como una shell cualquiera con `exec "$@"`).
    let shell = bin.join("shell");
    executable(
        &shell,
        "#!/bin/sh\ncat /proc/$$/cmdline > cmdline.tmp && mv cmdline.tmp cmdline\n\
         env > shell_env\n\
         shift 3\nexec \"$@\"\n",
    );
    // El `claude` falso: apunta su orden y su entorno.
    executable(
        &bin.join("claude"),
        "#!/bin/sh\ncat /proc/$$/cmdline > claude_cmdline\nenv > env.tmp && mv env.tmp env\n\
         exec sleep 60\n",
    );
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    // Esta prueba es su propio proceso (un fichero de tests/): cambiar el entorno no toca a otras.
    unsafe {
        std::env::set_var("NIDO_HOME", tmp.path().join("nido"));
        std::env::set_var("HOME", &home);
        std::env::set_var("NIDO_EXE", env!("CARGO_BIN_EXE_nido"));
        std::env::set_var("SHELL", &shell);
        std::env::set_var("NIDO_UTEBO_URL", "http://utebo.prueba:1234/");
        // La del usuario: no la hereda la sesión.
        std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-del-usuario");
        // Sin el MCP de nido: aquí no hay `claude` al que preguntar.
        std::env::remove_var("PATH");
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin.display()));
    }
    let paths = Paths::from_env();
    launch::set_mcp(&paths, false).unwrap();
    std::fs::create_dir_all(&paths.config).unwrap();
    std::fs::write(paths.token(), TOKEN).unwrap();
    let state = AppState::new(paths.clone(), Launcher::Detached, Some(TOKEN.into()), true).unwrap();
    // Los modelos los pide a uno que no contesta, enseguida: los de su fichero.
    state.utebo.set_base_url("http://127.0.0.1:9");
    let cwd = tmp.path().join("proyecto");
    std::fs::create_dir_all(&cwd).unwrap();
    let session = Session {
        id: nido::registry::new_id(),
        name: "ia".into(),
        cwd: cwd.clone(),
        argv: nido::claude::new_argv("ia", "sid-1"),
        env: vec![],
        autostart: false,
        created: 0,
        claude: Some(ClaudeLink {
            session_id: "sid-1".into(),
            config_dir: Some(nido::utebo::config_dir(&paths.home)),
            account: None,
            inside_shell: false,
        }),
        folder: None,
        finished: 0,
        stopped: 0,
        seen: 0,
        opened_by: None,
        alerts: vec![],
        provider: Some(nido::utebo::Provider::Utebo {
            model: "glm".into(),
        }),
        privileged: false,
        browser: None,
    };
    let id = state.registry.lock().await.add(session).unwrap().id;

    // Sin clave: el guardián no la arranca y dice por qué.
    let token = launch::new_launch_token().unwrap();
    launch::start(&paths, Launcher::Detached, &id, Some(&token)).unwrap();
    let mut why = launch::Launched::Pending;
    for _ in 0..100 {
        why = launch::launched(&paths, &id, &token);
        if why != launch::Launched::Pending {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        why,
        launch::Launched::Died(nido::utebo::MISSING_KEY.to_owned())
    );
    assert!(!cwd.join("cmdline").exists());

    // Con clave: la shell no la ve (ni nada de utebo/ia), y Claude la tiene en su entorno.
    state.utebo.set_key(KEY, 1).unwrap();
    launch::start(&paths, Launcher::Detached, &id, None).unwrap();
    assert!(wait_file(&cwd.join("env")).await, "no arrancó");
    let cmdline = read(&cwd, "cmdline");
    assert!(cmdline.contains("claude"), "{cmdline:?}");
    assert!(cmdline.contains(nido::utebo::EXEC_CMD), "{cmdline:?}");
    assert!(!cmdline.contains(KEY), "{cmdline:?}");
    let shell_env = read(&cwd, "shell_env");
    assert!(!shell_env.contains(KEY), "{shell_env}");
    assert!(!shell_env.contains("ANTHROPIC_AUTH_TOKEN"), "{shell_env}");
    assert!(!shell_env.contains("ANTHROPIC_API_KEY"), "{shell_env}");
    let env = claude_env(&cwd);
    let get = |k: &str| env.get(k).map(String::as_str);
    assert_eq!(get("ANTHROPIC_AUTH_TOKEN"), Some(KEY));
    assert_eq!(get("ANTHROPIC_API_KEY"), None);
    assert_eq!(
        get("CLAUDE_CONFIG_DIR").map(str::to_owned),
        Some(
            nido::utebo::config_dir(&paths.home)
                .to_string_lossy()
                .into_owned()
        )
    );
    assert_eq!(get("ANTHROPIC_BASE_URL"), Some("http://utebo.prueba:1234"));
    assert_eq!(get("ANTHROPIC_MODEL"), Some("glm"));
    assert!(!read(&cwd, "claude_cmdline").contains(KEY));
    // Ni en el registro.
    let reg = std::fs::read_to_string(paths.registry()).unwrap();
    assert!(!reg.contains(KEY));
    stopped(&paths, &id).await;

    // Con bash de verdad y un perfil que pone otro servidor, otra clave, otra configuración,
    // otro proveedor…: lo de utebo/ia gana, y lo que la mandaría a otro sitio no está.
    std::fs::write(
        home.join(".bash_profile"),
        format!(
            "export PATH=\"{}:$PATH\"\n\
             export ANTHROPIC_BASE_URL=http://otro.servidor\n\
             export ANTHROPIC_AUTH_TOKEN=sk-del-perfil\n\
             export CLAUDE_CONFIG_DIR=/tmp/otra-configuracion\n\
             export ANTHROPIC_MODEL=otro\n\
             export CLAUDE_CODE_MAX_CONTEXT_TOKENS=1\n\
             export ANTHROPIC_API_KEY=sk-ant-del-perfil\n\
             export CLAUDE_CODE_USE_BEDROCK=1\n\
             export CLAUDE_CODE_USE_VERTEX=1\n\
             export CLAUDE_CODE_OAUTH_TOKEN=token-del-perfil\n",
            bin.display()
        ),
    )
    .unwrap();
    std::fs::remove_file(cwd.join("env")).unwrap();
    unsafe { std::env::set_var("SHELL", "/bin/bash") };
    launch::start(&paths, Launcher::Detached, &id, None).unwrap();
    assert!(wait_file(&cwd.join("env")).await, "no arrancó con bash");
    let env = claude_env(&cwd);
    let get = |k: &str| env.get(k).map(String::as_str);
    assert_eq!(get("ANTHROPIC_AUTH_TOKEN"), Some(KEY));
    assert_eq!(get("ANTHROPIC_BASE_URL"), Some("http://utebo.prueba:1234"));
    assert_eq!(
        get("CLAUDE_CONFIG_DIR").map(str::to_owned),
        Some(
            nido::utebo::config_dir(&paths.home)
                .to_string_lossy()
                .into_owned()
        )
    );
    assert_eq!(get("ANTHROPIC_MODEL"), Some("glm"));
    assert_eq!(
        get("CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
        Some(nido::utebo::DEFAULT_CONTEXT.to_string().as_str())
    );
    for k in nido::utebo::UNSET {
        assert_eq!(get(k), None, "{k}");
    }
    let cmdline = read(&cwd, "claude_cmdline");
    assert!(cmdline.contains("claude"), "{cmdline:?}");
    assert!(!cmdline.contains(KEY), "{cmdline:?}");

    // Cambiar en marcha a un modelo con otra ventana de contexto: se reinicia con el entorno
    // nuevo (la ventana va en el entorno de Claude, y `/model` no la cambia).
    std::fs::write(
        paths.state.join("utebo-models.json"),
        r#"[{"id":"glm","name":"GLM"},{"id":"deepseek","name":"DeepSeek","context":64000}]"#,
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let app = server::router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::fs::remove_file(cwd.join("env")).unwrap();
    let path = format!("/api/v1/sessions/{id}/model");
    let (code, v): (u16, Value) = tokio::task::spawn_blocking(move || {
        nido::client::Api {
            addr,
            token: Some(TOKEN.into()),
        }
        .request("POST", &path, Some(&json!({"model": "deepseek"})))
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["model"], "deepseek");
    assert_eq!(v["restarted"], true, "{v}");
    assert!(wait_file(&cwd.join("env")).await, "no se reinició");
    let env = claude_env(&cwd);
    assert_eq!(
        env.get("ANTHROPIC_MODEL").map(String::as_str),
        Some("deepseek")
    );
    assert_eq!(
        env.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .map(String::as_str),
        Some("64000")
    );
    let reg = std::fs::read_to_string(paths.registry()).unwrap();
    assert!(reg.contains("deepseek"), "{reg}");
    stopped(&paths, &id).await;

    // La clave se va entre el guardián y `nido utebo-exec` (aquí, la quita la shell): la nota de
    // salida dice que falta, como si no hubiera arrancado el guardián, y la sesión espera a que
    // vuelva para arrancar sola.
    let shell = bin.join("shell-sin-clave");
    executable(
        &shell,
        &format!(
            "#!/bin/sh\nrm -f '{}'\nshift 3\nexec \"$@\"\n",
            nido::utebo::key_file(&paths.state).display()
        ),
    );
    unsafe { std::env::set_var("SHELL", &shell) };
    // La nota de la parada de antes no cuenta: el guardián de antes la escribe después de cerrar
    // el socket y antes de soltar el pidfile.
    for _ in 0..100 {
        if !paths.pidfile(&id).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    launch::clear_launch_marks(&paths, &id);
    launch::start(&paths, Launcher::Detached, &id, None).unwrap();
    let mut why = None;
    for _ in 0..100 {
        why = launch::exit_reason(&paths, &id);
        if why.is_some() && !paths.pidfile(&id).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(why.as_deref(), Some(nido::utebo::MISSING_KEY));
    assert_eq!(nido::utebo::waiting_for_key(&state).await, vec![id.clone()]);
}
