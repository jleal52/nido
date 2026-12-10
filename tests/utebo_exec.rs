//! `nido utebo-exec`, el que pone el entorno de utebo/ia a Claude (lo lanza la shell del
//! guardián): sin clave, o en una sesión de utebo/ia que no es de Claude, no lanza nada y deja su
//! motivo para la nota de salida del guardián (así la sesión se reintenta sola al volver la
//! clave); en una sesión que no es de utebo/ia, tampoco lanza nada.

// Con sh.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

use nido::launch::{self, Paths};
use nido::registry::{ClaudeLink, Registry, Session};

const KEY: &str = "sk-utebo-exec-de-prueba-0123";

fn session(name: &str, cwd: &Path, claude: bool, utebo: bool) -> Session {
    Session {
        id: nido::registry::new_id(),
        name: name.into(),
        cwd: cwd.to_owned(),
        argv: nido::claude::new_argv(name, "sid-1"),
        env: vec![],
        autostart: false,
        created: 0,
        claude: claude.then(|| ClaudeLink {
            session_id: "sid-1".into(),
            config_dir: None,
            account: None,
            inside_shell: false,
        }),
        folder: None,
        finished: 0,
        stopped: 0,
        seen: 0,
        opened_by: None,
        alerts: vec![],
        provider: utebo.then(|| nido::utebo::Provider::Utebo {
            model: "glm".into(),
        }),
        privileged: false,
        browser: None,
    }
}

/// `nido utebo-exec <id> -- sh -c …`: lo que dice al fallar, y si llegó a lanzar la orden (que
/// apunta la clave que ve en `ran`).
fn exec(root: &Path, cwd: &Path, id: &str) -> (bool, String, Option<String>) {
    let _ = std::fs::remove_file(cwd.join("ran"));
    let out = Command::new(env!("CARGO_BIN_EXE_nido"))
        .env("NIDO_HOME", root)
        .env("HOME", root.join("home"))
        .env("NIDO_UTEBO_URL", "http://utebo.prueba:1234/")
        .current_dir(cwd)
        .args(["utebo-exec", id, "--", "sh", "-c"])
        .arg("echo \"$ANTHROPIC_AUTH_TOKEN\" > ran")
        .output()
        .unwrap();
    let ran = std::fs::read_to_string(cwd.join("ran"))
        .ok()
        .map(|s| s.trim().to_owned());
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        ran,
    )
}

#[test]
fn utebo_exec_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("nido");
    let paths = Paths {
        runtime: root.join("run"),
        data: root.join("data"),
        state: root.join("state"),
        config: root.join("config"),
        home: root.join("home"),
        server: None,
    };
    let cwd = tmp.path().join("proyecto");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&paths.home).unwrap();
    let mut registry = Registry::load(&paths.registry()).unwrap();
    let ia = registry.add(session("ia", &cwd, true, true)).unwrap().id;
    let plain = registry
        .add(session("normal", &cwd, true, false))
        .unwrap()
        .id;
    let shell = registry
        .add(session("shell", &cwd, false, true))
        .unwrap()
        .id;
    for id in [&ia, &plain, &shell] {
        std::fs::create_dir_all(paths.session_state(id)).unwrap();
    }

    // Sin clave: no lanza nada, y su motivo queda para la nota del guardián.
    let (ok, err, ran) = exec(&root, &cwd, &ia);
    assert!(!ok);
    assert!(err.contains(nido::utebo::MISSING_KEY), "{err}");
    assert_eq!(ran, None);
    assert_eq!(
        launch::take_exec_note(&paths, &ia),
        Some(nido::utebo::MISSING_KEY)
    );
    // Se lee una vez.
    assert_eq!(launch::take_exec_note(&paths, &ia), None);

    // Una sesión que no es de utebo/ia: tampoco (ni con la clave puesta), y sin motivo de utebo/ia.
    let key = nido::utebo::key_file(&paths.state);
    std::fs::create_dir_all(key.parent().unwrap()).unwrap();
    std::fs::write(&key, KEY).unwrap();
    let (ok, err, ran) = exec(&root, &cwd, &plain);
    assert!(!ok);
    assert!(err.contains("no es una sesión de utebo/ia"), "{err}");
    assert_eq!(ran, None);
    assert_eq!(launch::take_exec_note(&paths, &plain), None);

    // Una de utebo/ia que no es de Claude.
    let (ok, err, ran) = exec(&root, &cwd, &shell);
    assert!(!ok);
    assert!(err.contains(nido::utebo::NO_CLAUDE), "{err}");
    assert_eq!(ran, None);
    assert_eq!(
        launch::take_exec_note(&paths, &shell),
        Some(nido::utebo::NO_CLAUDE)
    );

    // Una que no existe.
    let (ok, _, ran) = exec(&root, &cwd, "no-existe");
    assert!(!ok);
    assert_eq!(ran, None);

    // Con la clave: la lanza con ella en el entorno, y sin motivo.
    let (ok, err, ran) = exec(&root, &cwd, &ia);
    assert!(ok, "{err}");
    assert_eq!(ran.as_deref(), Some(KEY));
    assert_eq!(launch::take_exec_note(&paths, &ia), None);

    // Lo que no es uno de sus motivos no cuenta (no se puede hacer pasar por la falta de clave).
    std::fs::write(paths.session_state(&ia).join("utebo.exit"), "otra cosa").unwrap();
    assert_eq!(launch::take_exec_note(&paths, &ia), None);
}
