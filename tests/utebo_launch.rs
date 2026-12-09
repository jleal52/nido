//! Arrancar una sesión de utebo/ia de punta a punta, con el guardián de verdad (`nido holder`) en
//! un directorio temporal y una «shell» falsa que apunta lo que recibe: la clave llega en el
//! entorno del proceso, nunca en su orden (`/proc/<pid>/cmdline`), y sin ella no arranca y se
//! dice por qué.

// Con sh y /proc: solo en Linux.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use nido::launch::{self, Launcher, Paths};
use nido::registry::{ClaudeLink, Session};
use nido::server::AppState;

const KEY: &str = "sk-utebo-de-punta-a-punta-0123";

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

#[tokio::test(flavor = "multi_thread")]
async fn the_key_goes_only_in_the_environment() {
    let _limit = nido::watchdog::limit(Duration::from_secs(60));
    let tmp = tempfile::tempdir().unwrap();
    let _cleanup = KillHolders(tmp.path().join("nido/run"));
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // La «shell» de login: apunta su orden (la de /proc, como la vería cualquiera) y su entorno.
    let shell = bin.join("shell");
    std::fs::write(
        &shell,
        "#!/bin/sh\ncat /proc/$$/cmdline > cmdline.tmp && mv cmdline.tmp cmdline\n\
         printf '%s' \"${ANTHROPIC_AUTH_TOKEN:-nada}\" > token\n\
         printf '%s' \"${ANTHROPIC_API_KEY:-nada}\" > api_key\n\
         printf '%s' \"${CLAUDE_CONFIG_DIR:-nada}\" > config_dir\n\
         printf '%s' \"${ANTHROPIC_BASE_URL:-nada}\" > base_url\n\
         printf '%s' \"${ANTHROPIC_MODEL:-nada}\" > model\n\
         exec sleep 60\n",
    )
    .unwrap();
    std::fs::set_permissions(&shell, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // Esta prueba es su propio proceso (un fichero de tests/): cambiar el entorno no toca a otras.
    unsafe {
        std::env::set_var("NIDO_HOME", tmp.path().join("nido"));
        std::env::set_var("HOME", tmp.path().join("home"));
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
    let state = AppState::new(paths.clone(), Launcher::Detached, None, true).unwrap();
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

    // Con clave: arranca con ella en el entorno y en ningún argumento.
    state.utebo.set_key(KEY, 1).unwrap();
    launch::start(&paths, Launcher::Detached, &id, None).unwrap();
    assert!(wait_file(&cwd.join("model")).await, "no arrancó");
    let cmdline = read(&cwd, "cmdline");
    assert!(cmdline.contains("claude"), "{cmdline:?}");
    assert!(!cmdline.contains(KEY), "{cmdline:?}");
    assert!(
        cmdline.contains("unset ANTHROPIC_API_KEY; exec \"$@\""),
        "{cmdline:?}"
    );
    assert_eq!(read(&cwd, "token"), KEY);
    assert_eq!(read(&cwd, "api_key"), "nada");
    assert_eq!(
        read(&cwd, "config_dir"),
        nido::utebo::config_dir(&paths.home).to_string_lossy()
    );
    assert_eq!(read(&cwd, "base_url"), "http://utebo.prueba:1234");
    assert_eq!(read(&cwd, "model"), "glm");
    // Ni en el registro.
    let reg = std::fs::read_to_string(paths.registry()).unwrap();
    assert!(!reg.contains(KEY));
    launch::stop(&paths, Launcher::Detached, &id).unwrap();
}
