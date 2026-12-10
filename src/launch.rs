//! Arrancar y parar guardianes, y decidir con qué orden arranca cada sesión.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::claude;
use crate::holder::HolderConfig;
use crate::registry::Session;

/// Dónde vive cada cosa. Con `NIDO_HOME` (pruebas), todo debajo de ese directorio.
#[derive(Debug, Clone)]
pub struct Paths {
    pub runtime: PathBuf,
    pub data: PathBuf,
    pub state: PathBuf,
    /// Configuración (`~/.config/nido`): el token, la clave de los avisos de Apple…
    pub config: PathBuf,
    pub home: PathBuf,
    /// La API de este nido (`nido serve`), para el `nido mcp` de sus sesiones (`NIDO_SERVER`).
    pub server: Option<std::net::SocketAddr>,
}

impl Paths {
    pub fn from_env() -> Self {
        let home = crate::sys::home().unwrap_or_else(|| "/".into());
        if let Some(root) = std::env::var_os("NIDO_HOME").map(PathBuf::from) {
            return Self {
                runtime: root.join("run"),
                data: root.join("data"),
                state: root.join("state"),
                config: root.join("config"),
                home,
                server: None,
            };
        }
        let xdg = |var: &str, default: &str| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(default))
                .join("nido")
        };
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(|d| PathBuf::from(d).join("nido"))
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!("nido-{}", crate::sys::user_tag()))
            });
        Self {
            runtime,
            data: xdg("XDG_DATA_HOME", ".local/share"),
            state: xdg("XDG_STATE_HOME", ".local/state"),
            config: xdg("XDG_CONFIG_HOME", ".config"),
            home,
            server: None,
        }
    }

    /// El token de la consola (y de los `nido mcp` de sus sesiones).
    pub fn token(&self) -> PathBuf {
        self.config.join("token")
    }

    pub fn registry(&self) -> PathBuf {
        self.data.join("sessions.json")
    }

    pub fn socket(&self, id: &str) -> PathBuf {
        self.runtime.join(format!("{id}.sock"))
    }

    pub fn pidfile(&self, id: &str) -> PathBuf {
        self.runtime.join(format!("{id}.pid"))
    }

    pub fn session_state(&self, id: &str) -> PathBuf {
        self.state.join("sessions").join(id)
    }

    pub fn history(&self, id: &str) -> PathBuf {
        self.session_state(id).join("history.ans")
    }

    /// La carpeta de la sesión «consultas» de la voz, absoluta (no la crea).
    pub fn consultas(&self) -> PathBuf {
        let dir = self.state.join(CONSULTAS_DIR);
        std::path::absolute(&dir).unwrap_or(dir)
    }

    /// ¿Va como privilegiada la sesión `s`? Su marca, salvo la de «consultas» de la voz, que va
    /// aislada y nunca lo es, y las de utebo/ia (`provider`: otro modelo, que no maneja las
    /// demás sesiones). Lo único que lo decide: al arrancarla, al llamar ella (las herramientas
    /// del MCP) y en lo que ven la web y la app.
    pub fn privileged(&self, s: &Session) -> bool {
        s.privileged && s.provider.is_none() && !self.is_consultas(&s.cwd)
    }

    /// ¿Es `cwd` la carpeta de «consultas»? Por la ruta, no por el nombre de la sesión: una que
    /// se llame así en otra carpeta es como cualquier otra. Escrita de otra forma (con un enlace
    /// por medio), también; pero si la de «consultas» es ella misma un enlace (la API no la da),
    /// la carpeta a la que lleva no lo es.
    pub fn is_consultas(&self, cwd: &Path) -> bool {
        let dir = self.consultas();
        let abs = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_owned());
        if abs == dir {
            return true;
        }
        std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
            && matches!(
                (std::fs::canonicalize(&abs), std::fs::canonicalize(&dir)),
                (Ok(a), Ok(b)) if a == b
            )
    }
}

/// La carpeta de la sesión «consultas» de la voz, debajo de `<state>`.
const CONSULTAS_DIR: &str = "consultas";

/// Con qué dirección hablan las sesiones de un `nido serve` que escucha en `bind`: siempre de
/// loopback (la API del MCP solo atiende ahí): la suya, o la de loopback si escucha en todas.
/// `None` si no escucha en loopback: su `nido mcp` no tendría con quién hablar.
pub fn sessions_server(bind: &[std::net::SocketAddr]) -> Option<std::net::SocketAddr> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let mut a = *bind
        .iter()
        .find(|a| a.ip().is_loopback() || a.ip().is_unspecified())?;
    if a.ip().is_unspecified() {
        a.set_ip(match a.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    Some(a)
}

/// Cómo se lanzan los guardianes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launcher {
    /// Unidad transitoria de systemd por sesión: sobrevive al gestor y tiene límite de memoria.
    Systemd,
    /// Proceso suelto en su propia sesión (`setsid`; en Windows, sin consola y fuera del trabajo
    /// del gestor): sin systemd, y en las pruebas.
    Detached,
}

impl Launcher {
    pub fn detect() -> Self {
        if cfg!(not(target_os = "linux")) {
            return Launcher::Detached;
        }
        let ok = Command::new("systemctl")
            .args(["--user", "is-system-running"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success() || s.code() == Some(1))
            .unwrap_or(false);
        if ok && std::env::var_os("NIDO_HOME").is_none() {
            Launcher::Systemd
        } else {
            Launcher::Detached
        }
    }
}

pub fn unit_name(id: &str) -> String {
    format!("nido-s-{id}")
}

/// Límite de memoria por sesión: un proceso desbocado se mata solo a sí mismo.
const MEMORY_MAX: &str = "4G";

/// Variables del entorno del gestor que el guardián necesita (systemd da un PATH mínimo, sin
/// `~/.local/bin`, donde están `claude` y `cswap`).
fn passthrough_env() -> Vec<(String, String)> {
    [
        "PATH",
        "HOME",
        "USERPROFILE",
        "USER",
        "SHELL",
        "LANG",
        "LC_ALL",
        "NIDO_HOME",
        "NIDO_EXE",
        crate::utebo::URL_ENV,
        crate::utebo::CONTEXT_ENV,
    ]
    .iter()
    .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
    .collect()
}

/// El ejecutable de nido. `NIDO_EXE`: en las pruebas, el binario de nido (`current_exe` sería el
/// del test).
pub fn nido_exe() -> io::Result<PathBuf> {
    match std::env::var_os("NIDO_EXE") {
        Some(p) => Ok(PathBuf::from(p)),
        None => std::env::current_exe(),
    }
}

/// La contraseña de un arranque, que el gestor le da al guardián por el entorno: la marca de
/// arrancada y la nota de salida la llevan, y así se sabe que son de este arranque y no de otro
/// (uno de antes o uno a la vez). Ni la hora vale para eso: el reloj del sistema de ficheros va
/// a saltos de milisegundos (o de segundos) y una marca recién escrita puede parecer de antes.
pub const LAUNCH_ENV: &str = "NIDO_LAUNCH";

/// Una contraseña de arranque nueva (`LAUNCH_ENV`): 16 bytes al azar, en hexadecimal.
pub fn new_launch_token() -> io::Result<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(io::Error::other)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Lanza el guardián de la sesión. `token`: la contraseña de este arranque (`LAUNCH_ENV`), si
/// alguien va a esperar a que arranque (`launched`).
pub fn start(paths: &Paths, launcher: Launcher, id: &str, token: Option<&str>) -> io::Result<()> {
    let exe = nido_exe()?;
    match launcher {
        Launcher::Systemd => {
            let mut cmd = Command::new("systemd-run");
            cmd.args(["--user", "--quiet", "--collect"])
                .arg(format!("--unit={}", unit_name(id)))
                .arg(format!("--property=MemoryMax={MEMORY_MAX}"))
                // SIGTERM al guardián (que cuelga al proceso de la sesión); SIGKILL a lo que quede.
                .arg("--property=KillMode=mixed")
                .arg("--property=TimeoutStopSec=10");
            for (k, v) in passthrough_env() {
                cmd.arg(format!("--setenv={k}={v}"));
            }
            if let Some(a) = paths.server {
                cmd.arg(format!("--setenv=NIDO_SERVER={a}"));
            }
            if let Some(t) = token {
                cmd.arg(format!("--setenv={LAUNCH_ENV}={t}"));
            }
            let out = cmd.arg(&exe).args(["holder", id]).output()?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(io::Error::other(format!("systemd-run: {}", err.trim())));
            }
        }
        Launcher::Detached => {
            let dir = paths.session_state(id);
            std::fs::create_dir_all(&dir)?;
            let log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("holder.log"))?;
            let mut cmd = Command::new(&exe);
            cmd.args(["holder", id])
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log);
            if let Some(a) = paths.server {
                cmd.env("NIDO_SERVER", a.to_string());
            }
            // Hereda el entorno del gestor: sin contraseña, ninguna (ni una que tuviera él).
            match token {
                Some(t) => cmd.env(LAUNCH_ENV, t),
                None => cmd.env_remove(LAUNCH_ENV),
            };
            let mut child = spawn_detached(&mut cmd)?;
            // Recogerlo al terminar para no dejar un zombi mientras viva el gestor.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
    Ok(())
}

/// Su propia sesión: no le llegan las señales del terminal del gestor.
#[cfg(unix)]
fn spawn_detached(cmd: &mut Command) -> io::Result<std::process::Child> {
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(cmd, || {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
}

/// Sin consola, en su propio grupo y fuera del trabajo (job) del gestor: si el Programador de
/// tareas para al gestor, que no se lleve las sesiones. Si el trabajo no deja salir, dentro.
#[cfg(windows)]
fn spawn_detached(cmd: &mut Command) -> io::Result<std::process::Child> {
    use crate::sys::win::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
    match cmd.spawn() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // Si el gestor muere, esta sesión irá detrás: que conste.
            eprintln!(
                "nido: el trabajo del gestor no deja salir al guardián; la sesión depende de él"
            );
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
            cmd.spawn()
        }
        r => r,
    }
}

/// Por qué terminó el último guardián de la sesión: lo escribe al salir (`write_exit_note`) y el
/// gestor lo lee si la sesión se muere al arrancarla, para decirlo en vez de quedarse callado.
fn exit_note_path(paths: &Paths, id: &str) -> PathBuf {
    paths.session_state(id).join("holder.exit")
}

/// Por qué terminó el último guardián de la sesión, según su nota de salida (de cualquier
/// arranque).
pub fn exit_reason(paths: &Paths, id: &str) -> Option<String> {
    let note = std::fs::read_to_string(exit_note_path(paths, id)).ok()?;
    let (_, why) = note.split_once('\n')?;
    Some(why.trim().to_owned())
}

/// La marca de que el guardián ya arrancó la sesión (`HolderConfig::ready_file`), con la
/// contraseña de su arranque dentro.
pub fn ready_path(paths: &Paths, id: &str) -> PathBuf {
    paths.session_state(id).join("holder.ready")
}

/// La nota de salida: la contraseña del arranque (vacía si no la hay), un salto de línea y el
/// motivo. Sin crear la carpeta: si ya no está (la sesión se borró), no se deja nada.
pub fn write_exit_note(paths: &Paths, id: &str, token: &str, why: &str) {
    let _ = std::fs::write(exit_note_path(paths, id), format!("{token}\n{why}"));
}

/// Por qué `nido utebo-exec` no lanzó el programa de la sesión (falta la clave, o no es Claude).
/// Lo lanza la shell del guardián, que solo ve «terminó con el código 1»: con esto, la nota de
/// salida dice lo mismo que si hubiera fallado el guardián (`holder_config`), y la sesión se
/// reintenta sola al volver la clave (`utebo::waiting_for_key`).
fn exec_note_path(paths: &Paths, id: &str) -> PathBuf {
    paths.session_state(id).join("utebo.exit")
}

/// Lo escribe `nido utebo-exec` si no puede lanzar el programa.
pub fn write_exec_note(paths: &Paths, id: &str, why: &str) {
    let _ = std::fs::write(exec_note_path(paths, id), why);
}

/// Lo que dejó `nido utebo-exec` (y lo borra): solo sus motivos conocidos, para que nada más pueda
/// hacerse pasar por ellos.
pub fn take_exec_note(paths: &Paths, id: &str) -> Option<&'static str> {
    let path = exec_note_path(paths, id);
    let note = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    [crate::utebo::MISSING_KEY, crate::utebo::NO_CLAUDE]
        .into_iter()
        .find(|why| note.trim() == *why)
}

/// Cómo va el guardián que se lanzó con la contraseña `token` (lo de otro arranque no cuenta,
/// aunque no se pudiera borrar o lo escriba otro guardián a la vez).
#[derive(Debug, PartialEq)]
pub enum Launched {
    /// Arrancó la sesión (aunque luego haya terminado: un programa que acaba enseguida también
    /// arrancó bien).
    Ready,
    /// Terminó sin llegar a arrancarla, y por qué.
    Died(String),
    /// Aún nada.
    Pending,
}

pub fn launched(paths: &Paths, id: &str, token: &str) -> Launched {
    // Sin contraseña no se puede saber de quién es nada.
    if token.is_empty() {
        return Launched::Pending;
    }
    let ready = std::fs::read_to_string(ready_path(paths, id)).unwrap_or_default();
    if ready.trim() == token {
        return Launched::Ready;
    }
    let note = std::fs::read_to_string(exit_note_path(paths, id)).unwrap_or_default();
    if let Some((t, why)) = note.split_once('\n')
        && t.trim() == token
    {
        let why = why.trim();
        return Launched::Died(if why.is_empty() {
            "el guardián terminó".to_owned()
        } else {
            why.to_owned()
        });
    }
    Launched::Pending
}

/// Antes de lanzar el guardián: lo que quedara del arranque anterior (no hace falta para
/// `launched`, que mira la contraseña, pero así no se queda por ahí).
pub fn clear_launch_marks(paths: &Paths, id: &str) {
    let _ = std::fs::remove_file(exit_note_path(paths, id));
    let _ = std::fs::remove_file(ready_path(paths, id));
    let _ = std::fs::remove_file(exec_note_path(paths, id));
}

/// Hay un guardián atendiendo en el socket de la sesión.
pub fn is_alive(paths: &Paths, id: &str) -> bool {
    crate::ipc::probe(&paths.socket(id))
}

pub fn holder_pid(paths: &Paths, id: &str) -> Option<i32> {
    std::fs::read_to_string(paths.pidfile(id))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Cuándo arrancó el guardián de la sesión: cuando escribió su pid (al reiniciarla, otra vez).
pub fn holder_started(paths: &Paths, id: &str) -> Option<std::time::SystemTime> {
    std::fs::metadata(paths.pidfile(id)).ok()?.modified().ok()
}

/// Quién es el guardián de una sesión: su pid y cuándo lo escribió (`holder_started`). Solo el
/// pid no basta: Windows los reutiliza enseguida, y al reiniciarla el nuevo puede tener el mismo.
pub type HolderId = (i32, Option<std::time::SystemTime>);

pub fn holder_id(paths: &Paths, id: &str) -> Option<HolderId> {
    Some((holder_pid(paths, id)?, holder_started(paths, id)))
}

/// El proceso del guardián sigue existiendo (aunque ya no atienda en el socket).
pub fn holder_running(paths: &Paths, id: &str) -> bool {
    holder_pid(paths, id)
        .and_then(|p| u32::try_from(p).ok())
        .is_some_and(|p| crate::sys::pid_alive(p) && is_holder_of(p, id))
}

/// ¿Es `pid` el guardián de la sesión `id`? El pidfile puede ser viejo (un guardián que murió
/// sin borrarlo) y su número, de otro proceso que lo heredó, incluso otro de nido (el guardián
/// de otra sesión, un `nido mcp`, el gestor). Se mira el nombre (`nido`, o el del ejecutable
/// con el que se lanzan los guardianes) y los argumentos (`holder <id>`). En Windows los
/// argumentos no se leen: solo el nombre.
fn is_holder_of(pid: u32, id: &str) -> bool {
    let procfs = crate::claude::Procfs::default();
    let Some(comm) = procfs.comm(pid) else {
        return false;
    };
    let exe = nido_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()));
    let named = std::iter::once("nido".to_owned())
        .chain(exe)
        .any(|n| same_name(&comm, &n));
    if !named {
        return false;
    }
    match procfs.args(pid) {
        Some(args) => holder_args(&args, id),
        None => cfg!(windows),
    }
}

/// Los argumentos son los de un guardián de la sesión `id` (`nido holder <id>`).
fn holder_args(args: &[String], id: &str) -> bool {
    args.windows(2).any(|w| w[0] == "holder" && w[1] == id)
}

/// El nombre de un proceso (`comm`) es `name`. Linux lo corta a 15 caracteres.
fn same_name(comm: &str, name: &str) -> bool {
    comm.eq_ignore_ascii_case(name)
        || (comm.len() == 15 && name.len() > 15 && name.starts_with(comm))
}

/// Para la sesión: SIGTERM al guardián (cuelga al proceso; si no termina, SIGKILL a los 5 s). En
/// Windows se le pide por su tubería (la trama `Stop`); si no contesta, se termina su árbol.
pub fn stop(paths: &Paths, launcher: Launcher, id: &str) -> io::Result<()> {
    if launcher == Launcher::Systemd {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", "--no-block", &unit_name(id)])
            .status();
    }
    #[cfg(windows)]
    if crate::ipc::send_stop(&paths.socket(id)).is_ok() {
        return Ok(());
    }
    if let Some(pid) = holder_pid(paths, id).and_then(|p| u32::try_from(p).ok()) {
        // Que el pid (de un fichero que puede ser viejo) sea de verdad el guardián de esta sesión
        // y no otro proceso que heredó el número. En Windows, además, se termina el árbol entero.
        if !is_holder_of(pid, id) {
            return Ok(());
        }
        crate::sys::terminate(pid);
    }
    Ok(())
}

/// La orden para `busctl` que pide a systemd (el del usuario) una unidad propia, `name` (un
/// scope), para los procesos `pids`: los saca del cgroup de su sesión, y parar la sesión ya no
/// los mata.
pub fn scope_call(name: &str, pids: &[u32]) -> Vec<String> {
    let mut args: Vec<String> = [
        "--user",
        "--timeout=5",
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
        name,
        "fail",
        "1",
        "PIDs",
        "au",
    ]
    .map(str::to_owned)
    .to_vec();
    args.push(pids.len().to_string());
    args.extend(pids.iter().map(u32::to_string));
    args.push("0".into());
    args
}

/// Cuántas veces se pide a systemd, como mucho, sacar el demonio de una sesión.
const DAEMON_MOVE_ROUNDS: u64 = 3;
/// Lo que se espera, tras pedirlo, a que los procesos salgan de verdad del cgroup.
const DAEMON_MOVE_SETTLE: Duration = Duration::from_secs(1);
/// Lo más que tarda `move_daemon_out`: sus llamadas a systemd (`--timeout=5`) y sus esperas.
pub const DAEMON_MOVE_WORST: Duration =
    Duration::from_secs((5 + DAEMON_MOVE_SETTLE.as_secs()) * DAEMON_MOVE_ROUNDS);

/// El cgroup (v2) de `/proc/<pid>/cgroup` si es el de la unidad `unit` (`nido-s-<id>`).
pub fn cgroup_of<'a>(content: &'a str, unit: &str) -> Option<&'a str> {
    let end = format!("/{unit}.service");
    content
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(str::trim_end)
        .filter(|p| p.ends_with(&end))
}

/// Los procesos de un cgroup (su carpeta en `/sys/fs/cgroup`).
pub fn cgroup_members(dir: &Path) -> Vec<u32> {
    std::fs::read_to_string(dir.join("cgroup.procs"))
        .map(|c| c.lines().filter_map(|l| l.trim().parse().ok()).collect())
        .unwrap_or_default()
}

/// Saca del cgroup `cgroup` el demonio de Claude Code con lo suyo (ver
/// `claude::daemon_procs`), pidiéndolo con `call` (a systemd, ver `move_daemon_out`). Cuántos
/// procesos se movieron; error si el demonio o un Claude suyo sigue dentro.
pub fn move_out(
    procfs: &claude::Procfs,
    cgroup: &Path,
    call: &mut dyn FnMut(&[u32]) -> io::Result<()>,
) -> io::Result<usize> {
    let inside = || -> Vec<u32> {
        claude::daemon_procs(procfs, &cgroup_members(cgroup))
            .into_iter()
            .map(|(_, pid)| pid)
            .collect()
    };
    let mut moved = 0;
    let mut failed = None;
    // Un proceso que acaba entre medias (lo de un trabajo que trabaja) hace fallar la llamada
    // entera, y lo que nace entre medias se queda: otra vuelta con lo que quede.
    for _ in 0..DAEMON_MOVE_ROUNDS {
        let pids = inside();
        if pids.is_empty() {
            return Ok(moved);
        }
        match call(&pids) {
            Ok(()) => {
                moved += pids.len();
                // systemd los mueve tras contestar: hasta que salgan, antes de mirar otra vez
                // (si no, se pedirían otra vez, en otra unidad).
                wait_until(
                    || {
                        let now = cgroup_members(cgroup);
                        !pids.iter().any(|p| now.contains(p))
                    },
                    DAEMON_MOVE_SETTLE,
                );
            }
            Err(e) => failed = Some(e),
        }
    }
    // Lo que quede de paso (una orden que lanzó un trabajo) da igual; el demonio y sus Claude, no.
    let claudes = inside()
        .into_iter()
        .any(|p| procfs.comm(p).is_some_and(|n| claude::claude_comm(&n)));
    match (claudes, failed) {
        (false, _) => Ok(moved),
        (true, Some(e)) => Err(e),
        (true, None) => Err(io::Error::other("el demonio sigue en la sesión")),
    }
}

/// La carpeta del cgroup de la unidad de la sesión `id`, según su guardián.
#[cfg(target_os = "linux")]
fn unit_cgroup(paths: &Paths, id: &str) -> Option<PathBuf> {
    let holder = holder_pid(paths, id)?;
    let content = std::fs::read_to_string(format!("/proc/{holder}/cgroup")).ok()?;
    let path = cgroup_of(&content, &unit_name(id))?;
    Some(Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/')))
}

/// El demonio de Claude Code en la unidad de la sesión `id`, si está ahí (ver `move_daemon_out`).
#[cfg(target_os = "linux")]
pub fn daemon_in_unit(paths: &Paths, id: &str) -> Option<u32> {
    let dir = unit_cgroup(paths, id)?;
    claude::daemon_procs(&claude::Procfs::default(), &cgroup_members(&dir))
        .first()
        .map(|&(daemon, _)| daemon)
}

/// Con systemd: si el demonio de Claude Code está en la unidad de la sesión `id`, se pasa con lo
/// suyo a una unidad propia (un scope transitorio, pedido con `busctl`). Si no, parar la sesión
/// (que mata lo que quede en su cgroup) pararía también los trabajos en segundo plano de las
/// demás sesiones, y cuentan para su `MemoryMax`. Lo hace el escaneo en cuanto lo ve
/// (`AppState::adopt_daemons`) y, por si acaso, también al parar.
#[cfg(target_os = "linux")]
pub fn move_daemon_out(paths: &Paths, id: &str) -> io::Result<usize> {
    let Some(dir) = unit_cgroup(paths, id) else {
        return Ok(0);
    };
    let stamp = crate::registry::now_ms();
    let mut round = 0;
    move_out(&claude::Procfs::default(), &dir, &mut |pids| {
        round += 1;
        let name = format!("nido-claude-daemon-{stamp}-{round}.scope");
        let out = Command::new("busctl")
            .args(scope_call(&name, pids))
            .stdin(Stdio::null())
            .output()?;
        if out.status.success() {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr);
        Err(io::Error::other(format!("busctl: {}", err.trim())))
    })
}

/// Los demonios de Claude Code que el escaneo intentó sacar de una sesión sin conseguirlo: no
/// se vuelve a probar con cada escaneo, sino cada vez más espaciado.
#[derive(Default)]
pub struct DaemonMoves {
    failed: std::collections::HashMap<u32, (u32, std::time::Instant)>,
}

/// La primera espera tras fallar y la más larga.
const DAEMON_RETRY_FIRST: Duration = Duration::from_secs(30);
const DAEMON_RETRY_MAX: Duration = Duration::from_secs(30 * 60);

impl DaemonMoves {
    /// ¿Toca intentarlo con el demonio `pid`?
    pub fn due(&self, pid: u32, now: std::time::Instant) -> bool {
        self.failed.get(&pid).is_none_or(|&(_, next)| now >= next)
    }

    /// No se pudo: la próxima vez, más tarde (el doble cada vez). Lo que se espera.
    pub fn failed(&mut self, pid: u32, now: std::time::Instant) -> Duration {
        let n = self.failed.get(&pid).map_or(0, |&(n, _)| n);
        let wait = DAEMON_RETRY_FIRST
            .saturating_mul(1 << n.min(10))
            .min(DAEMON_RETRY_MAX);
        self.failed.insert(pid, (n + 1, now + wait));
        wait
    }

    /// Salió, o ya no está en ninguna sesión: se olvida.
    pub fn forget_except(&mut self, seen: &[u32]) {
        self.failed.retain(|p, _| seen.contains(p));
    }
}

pub fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    cond()
}

/// ¿Existe ya la conversación? (si no, es un Claude nuevo y aún no se puede retomar).
pub fn transcript_exists(config_dir: &Path, session_id: &str) -> bool {
    let Ok(projects) = std::fs::read_dir(config_dir.join("projects")) else {
        return false;
    };
    let file = format!("{session_id}.jsonl");
    projects.flatten().any(|p| p.path().join(&file).is_file())
}

/// Lo que corre la shell de login: el programa en su lugar.
const SHELL_EXEC: &str = "exec \"$@\"";

/// La orden pasa por la shell del usuario como login interactiva (`bash -lic 'exec "$@"' …`):
/// así tiene el mismo entorno que en una terminal normal (nvm, bun, go… en `.bashrc` y
/// `.profile`), y con `exec` la shell se convierte en el programa, sin quedarse en medio.
///
/// En Windows no hay shell de login: la orden va tal cual.
pub fn login_shell_wrap(argv: Vec<String>) -> Vec<String> {
    if cfg!(windows) {
        return argv;
    }
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/bash".into());
    let mut out = vec![shell, "-lic".into(), SHELL_EXEC.into(), "nido".into()];
    out.extend(argv);
    out
}

/// Si existe, las sesiones de Claude de este equipo se lanzan sin el MCP de nido (`nido mcp off`).
pub fn mcp_off_file(paths: &Paths) -> PathBuf {
    paths.config.join("mcp-off")
}

/// ¿Se lanzan las sesiones de Claude con el MCP de nido? Sí, salvo `nido mcp off`.
pub fn mcp_on(paths: &Paths) -> bool {
    !mcp_off_file(paths).exists()
}

/// Si una orden se lanza con el channel de nido, o por qué no.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelLaunch {
    Yes,
    /// No es `claude`, o el MCP está apagado (`nido mcp off`).
    No,
    /// Su Claude Code no conoce las opciones del channel (ver `claude::channels_supported`).
    OldClaude,
}

/// ¿Va `argv` con el channel de nido? Si es `claude`, con el MCP encendido y un Claude Code que
/// lo conozca: el de la orden si lleva ruta y, si no, el que se encuentra en el `PATH`.
pub fn channel_launch(paths: &Paths, argv: &[String]) -> ChannelLaunch {
    if !claude::is_claude(argv) || !mcp_on(paths) {
        return ChannelLaunch::No;
    }
    let named = Path::new(&argv[0]);
    let program = if named.components().count() > 1 {
        Some(named.to_owned())
    } else {
        let path = std::env::var_os("PATH");
        claude::find_program(path.as_deref(), &paths.home)
    };
    match program.map(|p| claude::channels_supported(&p)) {
        Some(Some(false)) => ChannelLaunch::OldClaude,
        _ => ChannelLaunch::Yes,
    }
}

/// `nido mcp on|off`: para las sesiones que arranquen a partir de ahora.
pub fn set_mcp(paths: &Paths, on: bool) -> io::Result<()> {
    let file = mcp_off_file(paths);
    if on {
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        std::fs::create_dir_all(&paths.config)?;
        std::fs::write(&file, "")
    }
}

/// Si existe, las sesiones de Claude de este equipo se lanzan con el MCP de navegadores
/// (`nido mcp-browser on`). Apagado por defecto: encendido, cada sesión carga todas las
/// herramientas del navegador.
pub fn mcp_browser_on_file(paths: &Paths) -> PathBuf {
    paths.config.join("mcp-browser-on")
}

/// ¿Se lanzan las sesiones de Claude con el MCP de navegadores? Solo con `nido mcp-browser on`.
pub fn mcp_browser_on(paths: &Paths) -> bool {
    mcp_browser_on_file(paths).exists()
}

/// `nido mcp-browser on|off`: para las sesiones que arranquen a partir de ahora.
pub fn set_mcp_browser(paths: &Paths, on: bool) -> io::Result<()> {
    let file = mcp_browser_on_file(paths);
    if on {
        std::fs::create_dir_all(&paths.config)?;
        std::fs::write(&file, "")
    } else {
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// El fichero de `--mcp-config` con `nido mcp-browser` (`<state>/mcp-browser.json`), escrito con
/// la ruta de este nido.
pub fn browser_mcp_config(paths: &Paths) -> io::Result<PathBuf> {
    let file = browser_mcp_path(paths);
    let body = serde_json::to_vec_pretty(&crate::mcp_browser::mcp_config(&nido_exe()?))?;
    if std::fs::read(&file).ok().as_deref() != Some(&body[..]) {
        std::fs::create_dir_all(&paths.state)?;
        crate::sys::write_private_atomic(&file, &body)?;
    }
    Ok(file)
}

/// Dónde va ese fichero, con la ruta entera (la que lleva `--mcp-config`).
pub fn browser_mcp_path(paths: &Paths) -> PathBuf {
    let file = paths.state.join(claude::BROWSER_MCP_FILE);
    std::path::absolute(&file).unwrap_or(file)
}

/// Lo que ningún Claude que lance nido puede leer ni tocar: la carpeta de los secretos (ver
/// `secrets.rs`), el token de la consola, el registro de sesiones (con ellos podría hablar con
/// nido como el usuario, o cambiarse la marca de privilegiada) y los tokens de los teléfonos.
pub fn guard_rules(paths: &Paths) -> Vec<String> {
    let mut rules = claude::secrets_rules(&paths.state.join("secrets"));
    rules.extend(claude::file_rules(&paths.token()));
    rules.extend(claude::file_rules(&paths.registry()));
    // Los tokens de los dispositivos (los avisos al móvil).
    rules.extend(claude::file_rules(&paths.data.join("phones.json")));
    // Y los de los navegadores.
    rules.extend(claude::file_rules(&paths.data.join("browsers.json")));
    rules
}

/// En el entorno de una sesión privilegiada (`Session::privileged`), `1`: su `nido mcp` enseña
/// las herramientas que solo tiene ella (`screen`, `type`, `keys`). Solo para enseñarlas: quien
/// decide si puede usarlas es `nido serve`, con su registro.
pub const PRIVILEGED_ENV: &str = "NIDO_PRIVILEGED";

/// La configuración con la que arranca el guardián de esta sesión: la orden tal cual, o, si
/// dentro hay un Claude con conversación, retomarla (directamente o escribiéndolo en la shell).
/// Si la orden es `claude` y el MCP está encendido, con el channel de nido (`channel`).
///
/// El Claude de la carpeta de «consultas» de la voz (`Paths::is_consultas`) va aislado de la
/// configuración del usuario (`claude::with_isolation`) y sin el MCP de nido: lo que lee o hace
/// vuelve al modelo de voz, y nido no lo necesita para esa sesión (lo que termina se sabe por el
/// estado de Claude, y las respuestas y el modo se escriben en su terminal). Se decide aquí, en
/// cada arranque (nueva, retomada, al reiniciarla o al arrancar el equipo), sin guardarlo en la
/// orden.
///
/// Una de utebo/ia sin clave en este equipo (o que no es de Claude) no arranca: el error dice por
/// qué (ver `utebo::session_env`), y nunca arranca como una de Claude.
pub fn holder_config(
    paths: &Paths,
    session: &Session,
    cols: u16,
    rows: u16,
) -> Result<HolderConfig, &'static str> {
    // Una vez: la clave se lee ahora, y lo que se lanza es con lo que se leyó.
    let utebo = crate::utebo::session_env(paths, session).transpose()?;
    let mut argv = session.argv.clone();
    let mut env = session.env.clone();
    let mut initial_input = None;
    // Ningún Claude que lance nido lee ni toca los secretos (ver `secrets.rs`), lleve o no el
    // MCP de nido.
    let rules = guard_rules(paths);
    let isolated = paths.is_consultas(&session.cwd);
    // La de «consultas» de la voz no puede ser privilegiada (va aislada).
    let privileged = paths.privileged(session);
    // La marca para su `nido mcp` (ver `PRIVILEGED_ENV`): solo la pone nido.
    env.retain(|(k, _)| k != PRIVILEGED_ENV);
    if privileged {
        env.push((PRIVILEGED_ENV.to_owned(), "1".to_owned()));
    }
    if let Some(link) = &session.claude {
        let config_dir = link
            .config_dir
            .clone()
            .unwrap_or_else(|| claude::default_config_dir(&paths.home));
        if transcript_exists(&config_dir, &link.session_id) {
            if link.inside_shell {
                let line = claude::resume_line(link, &rules, isolated, privileged);
                initial_input = Some(format!("{line}\r").into_bytes());
            } else {
                let (mut resume, resume_env) = claude::resume_argv(link);
                // Las opciones propias con las que se lanzó (`--model`, `--mcp-config`…), también.
                resume.extend(claude::extra_args(&session.argv));
                argv = resume;
                env.extend(resume_env);
            }
        }
    }
    // Un Claude escrito en una shell va sin él: `NIDO_CHANNEL` se quedaría en la shell, y otro
    // `claude` lanzado luego en ella recogería la bandeja sin channel.
    let channel = !isolated && channel_launch(paths, &argv) == ChannelLaunch::Yes;
    if channel {
        argv = claude::with_nido_mcp(&argv, true);
    }
    // Los navegadores (`nido mcp-browser on`), también solo en un `claude` lanzado directamente.
    // Lo de nido sale antes (de una orden guardada, o al retomar): apagado, no se queda.
    argv = claude::without_browser_mcp(&argv, &browser_mcp_path(paths));
    if !isolated && claude::is_claude(&argv) && mcp_browser_on(paths) {
        match browser_mcp_config(paths) {
            Ok(config) => argv = claude::with_browser_mcp(&argv, &config),
            Err(e) => eprintln!("nido: sin el MCP de navegadores en {}: {e}", session.name),
        }
    }
    // La marca y el modo de permisos van juntos: sin ella, fuera lo que la dejaría sin permisos
    // aunque lo lleve su orden (también lo propio que se añade al retomar).
    argv = claude::with_privilege(&argv, privileged);
    if isolated {
        argv = claude::with_isolation(&argv);
    }
    argv = claude::with_secrets_guard(&argv, &rules);
    let mut argv = login_shell_wrap(argv);
    // Una de utebo/ia: el entorno del script `claude-ia`, con la clave, y sin lo que la mandaría a
    // otro sitio (`utebo::UNSET`). La shell de login lee el perfil del usuario antes de la orden, y
    // el perfil podría cambiar esas variables: la shell no las recibe, y lanza la orden por
    // `nido utebo-exec`, que pone el entorno de utebo/ia (con la clave, leída entonces) después
    // del perfil. En la orden, solo el id de la sesión. Sin shell de login (Windows), en el
    // entorno.
    let mut env_remove = Vec::new();
    if let Some(utebo) = utebo {
        env_remove.extend(crate::utebo::UNSET.map(str::to_owned));
        if cfg!(unix) && argv.get(2).is_some_and(|a| a == SHELL_EXEC) {
            let nido = nido_exe().map_err(|_| crate::utebo::NO_EXE)?;
            let exec = [
                nido.to_string_lossy().into_owned(),
                crate::utebo::EXEC_CMD.to_owned(),
                session.id.clone(),
                "--".to_owned(),
            ];
            argv.splice(4..4, exec);
        } else {
            env.extend(utebo);
        }
    }
    Ok(HolderConfig {
        id: session.id.clone(),
        cwd: session.cwd.clone(),
        argv,
        channel,
        env,
        env_remove,
        socket: paths.socket(&session.id),
        history_file: Some(paths.history(&session.id)),
        history_max: 8 * 1024 * 1024,
        cols,
        rows,
        initial_input,
        // Las pone el guardián (`nido holder`): la marca, con la contraseña de su arranque.
        ready_file: None,
        pidfile: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{ClaudeLink, new_id, now};

    fn paths(root: &Path) -> Paths {
        Paths {
            runtime: root.join("run"),
            data: root.join("data"),
            state: root.join("state"),
            config: root.join("config"),
            home: root.join("home"),
            server: None,
        }
    }

    #[test]
    fn the_cgroup_of_a_session() {
        let c = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/nido-s-ab12.service\n";
        assert_eq!(
            cgroup_of(c, "nido-s-ab12"),
            Some("/user.slice/user-1000.slice/user@1000.service/app.slice/nido-s-ab12.service")
        );
        assert_eq!(cgroup_of(c, "nido-s-ab"), None);
        assert_eq!(cgroup_of("0::/init.scope\n", "nido-s-ab12"), None);
    }

    /// Un cgroup de mentira con un demonio de Claude Code y lo suyo dentro.
    #[cfg(unix)]
    fn fake_session(tmp: &Path) -> (claude::Procfs, PathBuf) {
        let root = tmp.join("proc");
        let proc = |pid: u32, ppid: u32, comm: &str, args: &[&str]| {
            let d = root.join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("stat"), format!("{pid} ({comm}) S {ppid} 0 0 0")).unwrap();
            std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            let mut raw = args.join("\0");
            raw.push('\0');
            std::fs::write(d.join("cmdline"), raw).unwrap();
        };
        proc(30, 1, "nido", &["nido", "holder", "ab12"]);
        proc(40, 30, "claude", &["claude"]);
        proc(50, 40, "claude", &["claude", "daemon", "run"]);
        proc(60, 50, "2.1.329", &["claude", "bg-pty-host"]);
        proc(70, 60, "2.1.329", &["claude"]);
        let cgroup = tmp.join("cgroup");
        std::fs::create_dir_all(&cgroup).unwrap();
        std::fs::write(cgroup.join("cgroup.procs"), "30\n40\n50\n60\n70\n").unwrap();
        (claude::Procfs::at(&root), cgroup)
    }

    #[cfg(unix)]
    fn leave(cgroup: &Path, pids: &[u32]) {
        let left: Vec<String> = cgroup_members(cgroup)
            .into_iter()
            .filter(|p| !pids.contains(p))
            .map(|p| p.to_string())
            .collect();
        std::fs::write(cgroup.join("cgroup.procs"), left.join("\n")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_claude_code_daemon_leaves_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let (procfs, cgroup) = fake_session(tmp.path());
        let mut calls = Vec::new();
        let moved = move_out(&procfs, &cgroup, &mut |pids| {
            calls.push(pids.to_vec());
            leave(&cgroup, pids);
            Ok(())
        });
        assert_eq!(moved.unwrap(), 3);
        assert_eq!(calls, [vec![50, 60, 70]]);
        assert_eq!(cgroup_members(&cgroup), [30, 40]);
        // Ya fuera: nada que hacer.
        let moved = move_out(&procfs, &cgroup, &mut |_| panic!("otra vez"));
        assert_eq!(moved.unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_ends_meanwhile_does_not_leave_the_daemon_inside() {
        let tmp = tempfile::tempdir().unwrap();
        let (procfs, cgroup) = fake_session(tmp.path());
        let mut calls = 0;
        // La primera vez, systemd dice que no (uno de la lista acabó); la segunda, sí.
        let moved = move_out(&procfs, &cgroup, &mut |pids| {
            calls += 1;
            if calls == 1 {
                leave(&cgroup, &[70]);
                return Err(io::Error::other("No such process"));
            }
            leave(&cgroup, pids);
            Ok(())
        });
        assert_eq!(moved.unwrap(), 2);
        assert_eq!(calls, 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_session_without_the_daemon_costs_almost_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (procfs, cgroup) = fake_session(tmp.path());
        // Sin demonio (otro Claude cualquiera): nada, y sin recorrer todos los procesos.
        std::fs::write(tmp.path().join("proc/50/cmdline"), "claude\0--resume\0x\0").unwrap();
        assert!(claude::daemon_procs(&procfs, &cgroup_members(&cgroup)).is_empty());
        // Con él, tampoco hace falta.
        std::fs::write(tmp.path().join("proc/50/cmdline"), "claude\0daemon\0run\0").unwrap();
        assert_eq!(
            claude::daemon_procs(&procfs, &cgroup_members(&cgroup)).len(),
            3
        );
        assert_eq!(
            procfs.full_scans.load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn what_is_born_while_the_daemon_leaves_also_leaves() {
        let tmp = tempfile::tempdir().unwrap();
        let (procfs, cgroup) = fake_session(tmp.path());
        let mut calls = Vec::new();
        // Mientras se saca, el trabajo lanza algo (90): nace en la sesión, ya sin su demonio.
        let moved = move_out(&procfs, &cgroup, &mut |pids| {
            calls.push(pids.to_vec());
            leave(&cgroup, pids);
            if calls.len() == 1 {
                let d = tmp.path().join("proc/90");
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join("stat"), "90 (2.1.329) S 70 0 0 0").unwrap();
                std::fs::write(d.join("comm"), "2.1.329\n").unwrap();
                let mut now = std::fs::read_to_string(cgroup.join("cgroup.procs")).unwrap();
                now.push_str("\n90\n");
                std::fs::write(cgroup.join("cgroup.procs"), now).unwrap();
            }
            Ok(())
        });
        assert_eq!(moved.unwrap(), 4);
        assert_eq!(calls, [vec![50, 60, 70], vec![90]]);
        assert_eq!(cgroup_members(&cgroup), [30, 40]);
    }

    #[cfg(unix)]
    #[test]
    fn it_waits_until_systemd_has_moved_them() {
        let tmp = tempfile::tempdir().unwrap();
        let (procfs, cgroup) = fake_session(tmp.path());
        let mut calls = 0;
        // systemd contesta antes de moverlos: no se pide otra vez mientras tanto.
        let moved = move_out(&procfs, &cgroup, &mut |pids| {
            calls += 1;
            let (cgroup, pids) = (cgroup.clone(), pids.to_vec());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                leave(&cgroup, &pids);
            });
            Ok(())
        });
        assert_eq!(moved.unwrap(), 3);
        assert_eq!(calls, 1);
    }

    #[cfg(unix)]
    #[test]
    fn if_systemd_says_no_the_daemon_stays_and_it_is_said() {
        let tmp = tempfile::tempdir().unwrap();
        let (procfs, cgroup) = fake_session(tmp.path());
        let mut calls = 0;
        let moved = move_out(&procfs, &cgroup, &mut |_| {
            calls += 1;
            Err(io::Error::other("busctl: Access denied"))
        });
        assert_eq!(moved.unwrap_err().to_string(), "busctl: Access denied");
        assert_eq!(calls, 3);
    }

    #[test]
    fn a_daemon_that_could_not_leave_is_retried_less_and_less() {
        let mut m = DaemonMoves::default();
        let t = std::time::Instant::now();
        assert!(m.due(50, t));
        assert_eq!(m.failed(50, t), Duration::from_secs(30));
        assert!(!m.due(50, t + Duration::from_secs(29)));
        assert!(m.due(50, t + Duration::from_secs(30)));
        assert!(m.due(51, t), "otro demonio");
        assert_eq!(m.failed(50, t), Duration::from_secs(60));
        for _ in 0..20 {
            m.failed(50, t);
        }
        assert_eq!(m.failed(50, t), Duration::from_secs(30 * 60));
        m.forget_except(&[51]);
        assert!(m.due(50, t));
    }

    #[test]
    fn the_call_that_gives_the_claude_code_daemon_its_own_unit() {
        assert_eq!(
            scope_call("nido-claude-daemon-50-1.scope", &[50, 60, 70]).join(" "),
            "--user --timeout=5 call org.freedesktop.systemd1 /org/freedesktop/systemd1 \
             org.freedesktop.systemd1.Manager StartTransientUnit ssa(sv)a(sa(sv)) \
             nido-claude-daemon-50-1.scope fail 1 PIDs au 3 50 60 70 0"
        );
    }

    #[test]
    fn the_token_lives_with_the_config() {
        // Con `NIDO_HOME`, debajo de él, como lo demás: un nido de pruebas no usa (ni crea) el
        // token de verdad.
        assert_eq!(paths(Path::new("/r")).token(), Path::new("/r/config/token"));
    }

    #[test]
    fn sessions_talk_to_the_console_address() {
        let a = |s: &str| s.parse::<std::net::SocketAddr>().unwrap();
        assert_eq!(
            sessions_server(&[a("127.0.0.1:7693")]),
            Some(a("127.0.0.1:7693"))
        );
        assert_eq!(
            sessions_server(&[a("192.0.2.5:7690"), a("127.0.0.1:7695")]),
            Some(a("127.0.0.1:7695"))
        );
        // Escuchando en todas: por la de loopback.
        assert_eq!(
            sessions_server(&[a("0.0.0.0:7690")]),
            Some(a("127.0.0.1:7690"))
        );
        assert_eq!(sessions_server(&[a("[::]:7690")]), Some(a("[::1]:7690")));
        // Solo en otra dirección: la API del MCP solo contesta por loopback, no hay a dónde.
        assert_eq!(sessions_server(&[a("192.0.2.5:7690")]), None);
        assert_eq!(sessions_server(&[]), None);
    }

    fn claude_session(inside_shell: bool) -> Session {
        Session {
            id: new_id(),
            name: "proyecto".into(),
            cwd: "/w".into(),
            argv: if inside_shell {
                vec!["bash".into()]
            } else {
                claude::new_argv("proyecto", "sid-1")
            },
            env: vec![],
            autostart: true,
            created: now(),
            folder: None,
            finished: 0,
            stopped: 0,
            seen: 0,
            opened_by: None,
            alerts: vec![],
            privileged: false,
            claude: Some(ClaudeLink {
                session_id: "sid-1".into(),
                config_dir: None,
                account: None,
                inside_shell,
            }),
            provider: None,
            browser: None,
        }
    }

    #[test]
    fn new_claude_runs_as_is_until_its_conversation_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let s = claude_session(false);
        // Con el MCP de nido y sin leer los secretos.
        let rules = guard_rules(&p);
        let launched = |argv: &[String]| {
            claude::with_secrets_guard(&claude::with_nido_mcp(argv, true), &rules)
        };
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        assert!(
            cfg.argv.ends_with(&launched(&s.argv)),
            "sin transcripción: se lanza nuevo: {:?}",
            cfg.argv
        );

        let proj = p.home.join(".claude/projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sid-1.jsonl"), "{}").unwrap();
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        let resume = ["claude".to_string(), "--resume".into(), "sid-1".into()];
        assert!(cfg.argv.ends_with(&launched(&resume)), "{:?}", cfg.argv);
        // En Windows no hay shell de login: la orden va tal cual.
        if cfg!(unix) {
            assert_eq!(cfg.argv[1..4], ["-lic", "exec \"$@\"", "nido"]);
        }
        assert!(cfg.initial_input.is_none());
    }

    /// Con `nido mcp-browser on`, el `claude` de la sesión lleva `--mcp-config` con
    /// `nido mcp-browser`, una vez también al retomar; apagado (lo normal), no. Sin permisos de
    /// más: sus herramientas no van en `--allowedTools`.
    #[test]
    fn the_browser_mcp_goes_with_mcp_config_when_on() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        assert!(!mcp_browser_on(&p));
        let cfg = holder_config(&p, &claude_session(false), 80, 24).unwrap();
        assert!(!cfg.argv.iter().any(|a| a == "--mcp-config"));
        set_mcp_browser(&p, true).unwrap();
        assert!(mcp_browser_on(&p));
        let file = std::path::absolute(p.state.join("mcp-browser.json")).unwrap();
        let file_s = file.to_string_lossy().into_owned();
        let mut s = claude_session(false);
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        let at = cfg.argv.iter().position(|a| a == "--mcp-config").unwrap();
        assert_eq!(cfg.argv[at + 1], file_s);
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            v["mcpServers"]["nido-browser"]["args"],
            serde_json::json!(["mcp-browser"])
        );
        assert!(!cfg.argv.iter().any(|a| a.contains("nido-browser")));
        // Al retomar (con la orden guardada ya con ella), una sola vez.
        s.argv = cfg.argv[cfg.argv.iter().position(|a| a == "claude").unwrap()..].to_vec();
        let proj = p.home.join(".claude/projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sid-1.jsonl"), "{}").unwrap();
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        assert_eq!(
            cfg.argv.iter().filter(|a| **a == file_s).count(),
            1,
            "{:?}",
            cfg.argv
        );
        assert!(cfg.argv.iter().any(|a| a == "--resume"));
        // Un Claude dentro de una shell, no.
        let cfg = holder_config(&p, &claude_session(true), 80, 24).unwrap();
        assert!(!cfg.argv.contains(&file_s));
        set_mcp_browser(&p, false).unwrap();
        set_mcp_browser(&p, false).unwrap();
        assert!(!mcp_browser_on(&p));
        // Apagado, sale también de la orden guardada; el de otro (mismo nombre, otra carpeta) se
        // queda.
        let theirs = "/otra/mcp-browser.json".to_owned();
        s.argv.extend(["--mcp-config".to_owned(), theirs.clone()]);
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        assert!(!cfg.argv.contains(&file_s), "{:?}", cfg.argv);
        assert!(cfg.argv.contains(&theirs), "{:?}", cfg.argv);
    }

    #[test]
    fn claude_sessions_launch_with_the_nido_mcp_unless_it_is_off() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        // Sin leer los secretos, y luego las del MCP de nido.
        let rules = guard_rules(&p);
        let mut guard = vec!["--disallowedTools"];
        guard.extend(rules.iter().map(String::as_str));
        let mut flags = guard.clone();
        flags.extend([
            "--dangerously-load-development-channels",
            "server:nido",
            "--allowedTools",
        ]);
        flags.extend(claude::NIDO_TOOLS);
        let n = flags.len();
        let mut s = claude_session(false);
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        let at = cfg.argv.iter().position(|a| a == "claude").unwrap();
        assert_eq!(cfg.argv[at + 1..at + 1 + n], flags, "{:?}", cfg.argv);
        assert_eq!(cfg.argv[at + 1 + n], "--session-id");
        assert!(cfg.channel);
        // Al retomarla, una vez (aunque la orden guardada ya las tuviera).
        s.argv = claude::with_nido_mcp(&s.argv, true);
        s.argv.extend(["--model".to_owned(), "haiku".to_owned()]);
        let proj = p.home.join(".claude/projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sid-1.jsonl"), "{}").unwrap();
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        let at = cfg.argv.iter().position(|a| a == "claude").unwrap();
        let mut want = vec!["claude"];
        want.extend(&flags);
        want.extend(["--resume", "sid-1", "--model", "haiku"]);
        assert_eq!(cfg.argv[at..], want);
        assert!(cfg.channel);

        // Apagado: sin channel, pero tampoco lee los secretos.
        assert!(mcp_on(&p));
        set_mcp(&p, false).unwrap();
        assert!(!mcp_on(&p));
        let cfg = holder_config(&p, &claude_session(false), 80, 24).unwrap();
        let mut want = vec!["claude"];
        want.extend(&guard);
        want.extend(["--resume", "sid-1"]);
        let want: Vec<String> = want.into_iter().map(str::to_owned).collect();
        assert!(cfg.argv.ends_with(&want), "{:?}", cfg.argv);
        assert!(!cfg.channel);
        set_mcp(&p, true).unwrap();
        assert!(mcp_on(&p));
        // Dos veces seguidas, sin error.
        set_mcp(&p, true).unwrap();

        // Una shell no lleva channel: el Claude que se escriba en ella va sin las opciones.
        let cfg = holder_config(&p, &claude_session(true), 80, 24).unwrap();
        assert!(!cfg.channel);
        assert!(cfg.argv.ends_with(&["bash".to_string()]));
    }

    /// Una sesión de utebo/ia, como la crea la API: su configuración en `~/.claude-ia`.
    fn utebo_session(p: &Paths) -> Session {
        let mut s = claude_session(false);
        s.provider = Some(crate::utebo::Provider::Utebo {
            model: "glm".into(),
        });
        s.claude.as_mut().unwrap().config_dir = Some(crate::utebo::config_dir(&p.home));
        s
    }

    const UTEBO_KEY: &str = "sk-utebo-clave-de-prueba";

    fn save_utebo_key(p: &Paths) {
        crate::utebo::Utebo::new(&p.state, "http://127.0.0.1:9".into())
            .set_key(UTEBO_KEY, 1)
            .unwrap();
    }

    /// Lo que tendrá en su entorno el Claude que lance `cfg` (la configuración de `s`): en unix,
    /// encima de lo del guardián, lo que pone `nido utebo-exec` (`utebo::session_env`).
    fn launched_env(p: &Paths, s: &Session, cfg: &HolderConfig, k: &str) -> Option<String> {
        if cfg.argv.iter().any(|a| a == crate::utebo::EXEC_CMD)
            && let Some(Ok(env)) = crate::utebo::session_env(p, s)
            && let Some((_, v)) = env.iter().rev().find(|(n, _)| n == k)
        {
            return Some(v.clone());
        }
        env_of(cfg, k).map(str::to_owned)
    }

    fn env_of<'a>(cfg: &'a HolderConfig, k: &str) -> Option<&'a str> {
        cfg.env
            .iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }

    /// Una sesión de utebo/ia arranca con el entorno del script `claude-ia` y la clave solo en
    /// él (nunca en la orden), con el MCP, el channel y las reglas de los secretos de siempre.
    /// Sin clave (o sin Claude) no arranca, nunca como una de Claude, y se dice por qué.
    #[test]
    fn utebo_sessions_launch_with_their_environment() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let s = utebo_session(&p);
        // Sin clave: el guardián no la arranca.
        assert_eq!(
            holder_config(&p, &s, 80, 24).err(),
            Some(crate::utebo::MISSING_KEY)
        );
        // Sin Claude, tampoco (ni con clave).
        let mut bare = s.clone();
        bare.claude = None;
        bare.argv = vec!["bash".into()];
        assert_eq!(
            holder_config(&p, &bare, 80, 24).err(),
            Some(crate::utebo::NO_CLAUDE)
        );
        // Una de Claude, sin nada de esto.
        assert!(crate::utebo::session_env(&p, &claude_session(false)).is_none());
        let plain = holder_config(&p, &claude_session(false), 80, 24).unwrap();
        assert_eq!(env_of(&plain, "ANTHROPIC_BASE_URL"), None);
        assert!(plain.env_remove.is_empty());

        save_utebo_key(&p);
        assert_eq!(
            holder_config(&p, &bare, 80, 24).err(),
            Some(crate::utebo::NO_CLAUDE)
        );
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        let dir = crate::utebo::config_dir(&p.home);
        assert_eq!(
            launched_env(&p, &s, &cfg, "CLAUDE_CONFIG_DIR").as_deref(),
            Some(dir.to_str().unwrap())
        );
        assert_eq!(
            launched_env(&p, &s, &cfg, "ANTHROPIC_AUTH_TOKEN").as_deref(),
            Some(UTEBO_KEY)
        );
        assert_eq!(
            launched_env(&p, &s, &cfg, "ANTHROPIC_BASE_URL")
                .as_deref()
                .unwrap(),
            crate::utebo::base_url()
        );
        for k in [
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
        ] {
            assert_eq!(launched_env(&p, &s, &cfg, k).as_deref(), Some("glm"), "{k}");
        }
        for k in [
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_SMALL_FAST_MODEL",
        ] {
            assert_eq!(
                launched_env(&p, &s, &cfg, k).as_deref(),
                Some("chat-fast"),
                "{k}"
            );
        }
        // Con ella Claude Code desactiva los canales: no se pone.
        assert_eq!(
            launched_env(&p, &s, &cfg, "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"),
            None
        );
        // Claude Code no conoce el modelo: la ventana de contexto, la de por defecto.
        assert_eq!(
            launched_env(&p, &s, &cfg, "CLAUDE_CODE_MAX_CONTEXT_TOKENS").as_deref(),
            Some(crate::utebo::DEFAULT_CONTEXT.to_string().as_str())
        );
        // Sin lo que la mandaría a otro sitio: ni lo del gestor ni lo que ponga el perfil de la
        // shell, que además no puede cambiar lo de utebo/ia (la orden lo vuelve a poner desde
        // sus copias, por nombre).
        assert_eq!(cfg.env_remove, crate::utebo::UNSET);
        if cfg!(unix) {
            // La shell de login no recibe nada de utebo/ia: lo pone `nido utebo-exec` tras el
            // perfil, y la orden solo lleva el id de la sesión.
            assert_eq!(cfg.argv[1..4], ["-lic", "exec \"$@\"", "nido"]);
            assert_eq!(
                cfg.argv[4..8],
                [
                    nido_exe().unwrap().to_string_lossy().into_owned(),
                    crate::utebo::EXEC_CMD.to_owned(),
                    s.id.clone(),
                    "--".to_owned()
                ]
            );
            for (k, _) in crate::utebo::session_env(&p, &s).unwrap().unwrap() {
                assert_eq!(env_of(&cfg, &k), None, "{k}");
            }
        }
        // La clave, en ningún argumento.
        assert!(
            !cfg.argv.iter().any(|a| a.contains(UTEBO_KEY)),
            "{:?}",
            cfg.argv
        );
        // Lo de nido, igual que en las demás.
        let rules = guard_rules(&p);
        let launched = claude::with_secrets_guard(&claude::with_nido_mcp(&s.argv, true), &rules);
        assert!(cfg.argv.ends_with(&launched), "{:?}", cfg.argv);
        assert!(cfg.channel);

        // Al retomarla, su conversación está en `~/.claude-ia`.
        let proj = dir.join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sid-1.jsonl"), "{}").unwrap();
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        let at = cfg.argv.iter().position(|a| a == "claude").unwrap();
        assert!(
            cfg.argv[at..]
                .windows(2)
                .any(|w| w == ["--resume", "sid-1"])
        );
        assert_eq!(
            launched_env(&p, &s, &cfg, "ANTHROPIC_AUTH_TOKEN").as_deref(),
            Some(UTEBO_KEY)
        );
        assert_eq!(
            launched_env(&p, &s, &cfg, "CLAUDE_CONFIG_DIR").as_deref(),
            Some(dir.to_str().unwrap())
        );
        // Un modelo que no se puede poner en el entorno: el de por defecto.
        let mut odd = s.clone();
        odd.provider = Some(crate::utebo::Provider::Utebo {
            model: "a b".into(),
        });
        let cfg = holder_config(&p, &odd, 80, 24).unwrap();
        assert_eq!(
            launched_env(&p, &odd, &cfg, "ANTHROPIC_MODEL").as_deref(),
            Some("coder")
        );
        // Con la ventana de contexto que dijo utebo/ia del modelo, esa.
        std::fs::write(
            p.state.join("utebo-models.json"),
            r#"[{"id":"glm","name":"GLM","context":200000}]"#,
        )
        .unwrap();
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        assert_eq!(
            launched_env(&p, &s, &cfg, "CLAUDE_CODE_MAX_CONTEXT_TOKENS").as_deref(),
            Some("200000")
        );
    }

    /// La sesión «consultas» de la voz, como la crea la web: en su carpeta y sin orden.
    fn consultas_session(p: &Paths, inside_shell: bool) -> Session {
        let mut s = claude_session(inside_shell);
        s.name = "consultas".into();
        if !inside_shell {
            s.argv = claude::new_argv("consultas", "sid-1");
        }
        s.cwd = p.consultas();
        s
    }

    fn has_any(argv: &[String], opts: &[&str]) -> bool {
        argv.iter().any(|a| {
            opts.iter()
                .any(|o| a == o || a.starts_with(&format!("{o}=")))
        })
    }

    /// Las opciones que aíslan a Claude, o las del MCP de nido.
    const ISOLATION_OPTS: [&str; 3] = [
        "--setting-sources",
        "--permission-mode",
        "--strict-mcp-config",
    ];
    const NIDO_MCP_OPTS: [&str; 3] = [
        "--dangerously-load-development-channels",
        "--allowedTools",
        "--mcp-config",
    ];

    #[test]
    fn the_voice_consultas_session_runs_apart_from_the_user_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let s = consultas_session(&p, false);
        let rules = guard_rules(&p);
        // Sin leer los secretos, aislada y sin el MCP de nido (ni channel).
        let want = |rest: &[&str]| {
            let mut out = vec!["claude".to_owned(), "--disallowedTools".to_owned()];
            out.extend(rules.iter().cloned());
            out.extend(claude::ISOLATION.map(str::to_owned));
            out.extend(rest.iter().map(|a| a.to_string()));
            out
        };
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        let at = cfg.argv.iter().position(|a| a == "claude").unwrap();
        assert_eq!(
            cfg.argv[at..],
            want(&["--session-id", "sid-1", "-n", "consultas"])
        );
        assert!(!cfg.channel);
        assert!(!has_any(&cfg.argv, &NIDO_MCP_OPTS), "{:?}", cfg.argv);

        // Al reiniciarla (parada y arrancada, o al arrancar el equipo) se retoma su conversación:
        // igual de aislada, aunque la orden guardada diga otra cosa.
        let proj = p.home.join(".claude/projects/consultas");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sid-1.jsonl"), "{}").unwrap();
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        let at = cfg.argv.iter().position(|a| a == "claude").unwrap();
        assert_eq!(cfg.argv[at..], want(&["--resume", "sid-1"]));
        assert!(!cfg.channel);
        let mut own = s.clone();
        own.argv.extend(
            [
                "--permission-mode",
                "auto",
                "--mcp-config",
                "x.json",
                "--model",
                "haiku",
            ]
            .map(str::to_owned),
        );
        let cfg = holder_config(&p, &own, 80, 24).unwrap();
        let at = cfg.argv.iter().position(|a| a == "claude").unwrap();
        assert_eq!(
            cfg.argv[at..],
            want(&["--resume", "sid-1", "--model", "haiku"])
        );

        // Escrito en una shell, también.
        let cfg = holder_config(&p, &consultas_session(&p, true), 80, 24).unwrap();
        let line = String::from_utf8(cfg.initial_input.unwrap()).unwrap();
        assert!(
            line.contains(
                " --setting-sources 'project,local' --permission-mode default \
                           --strict-mcp-config --resume sid-1\r"
            ),
            "{line:?}"
        );
        assert!(!cfg.channel);
    }

    #[test]
    fn a_privileged_session_runs_without_permissions_and_says_so_to_its_mcp() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let skip = "--dangerously-skip-permissions";
        let privileged_env =
            |cfg: &HolderConfig| cfg.env.iter().any(|(k, v)| k == PRIVILEGED_ENV && v == "1");
        let mut s = claude_session(false);
        s.privileged = true;
        // Nueva: sin permisos y con la marca en el entorno (la que se ponga a mano, fuera).
        s.env = vec![(PRIVILEGED_ENV.into(), "0".into())];
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        assert!(cfg.argv.iter().any(|a| a == skip), "{:?}", cfg.argv);
        assert!(privileged_env(&cfg));
        assert_eq!(
            cfg.env.iter().filter(|(k, _)| k == PRIVILEGED_ENV).count(),
            1
        );
        // Retomada, con un modo propio en su orden: el suyo no.
        s.argv
            .extend(["--permission-mode", "plan"].map(str::to_owned));
        let proj = p.home.join(".claude/projects/w");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sid-1.jsonl"), "{}").unwrap();
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        assert!(cfg.argv.iter().any(|a| a == "--resume"), "{:?}", cfg.argv);
        assert!(cfg.argv.iter().any(|a| a == skip), "{:?}", cfg.argv);
        assert!(
            !has_any(&cfg.argv, &["--permission-mode"]),
            "{:?}",
            cfg.argv
        );

        // Sin la marca, lo que la dejaría sin permisos sale aunque lo lleve su orden, y su
        // entorno no dice que lo sea.
        s.privileged = false;
        s.env = vec![(PRIVILEGED_ENV.into(), "1".into())];
        s.argv
            .extend([skip, "--allow-dangerously-skip-permissions"].map(str::to_owned));
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        assert!(
            !has_any(&cfg.argv, &[skip, "--allow-dangerously-skip-permissions"]),
            "{:?}",
            cfg.argv
        );
        assert!(!cfg.env.iter().any(|(k, _)| k == PRIVILEGED_ENV));

        // Escrita en una shell, también.
        let mut sh = claude_session(true);
        sh.privileged = true;
        let cfg = holder_config(&p, &sh, 80, 24).unwrap();
        let line = String::from_utf8(cfg.initial_input.clone().unwrap()).unwrap();
        assert!(
            line.contains(&format!(" {skip} --resume sid-1\r")),
            "{line:?}"
        );
        assert!(privileged_env(&cfg));

        // La de «consultas» de la voz, nunca: va aislada.
        let mut c = consultas_session(&p, false);
        c.privileged = true;
        let cfg = holder_config(&p, &c, 80, 24).unwrap();
        assert!(!cfg.argv.iter().any(|a| a == skip), "{:?}", cfg.argv);
        assert!(!privileged_env(&cfg));

        // Una de utebo/ia, tampoco (aunque tuviera la marca).
        let mut u = claude_session(false);
        u.privileged = true;
        assert!(p.privileged(&u));
        u.provider = Some(crate::utebo::Provider::Utebo {
            model: "glm".into(),
        });
        assert!(!p.privileged(&u));
    }

    #[test]
    fn only_the_consultas_folder_isolates_a_session() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        // Una sesión que se llama «consultas» en otra carpeta, como cualquier otra.
        let mut s = consultas_session(&p, false);
        for cwd in [
            PathBuf::from("/w"),
            p.state.clone(),
            p.consultas().join("sub"),
        ] {
            s.cwd = cwd;
            let cfg = holder_config(&p, &s, 80, 24).unwrap();
            assert!(!has_any(&cfg.argv, &ISOLATION_OPTS), "{:?}", cfg.argv);
            assert!(cfg.channel, "{:?}", s.cwd);
        }
        // Su carpeta escrita de otra forma, sí.
        assert!(p.is_consultas(&p.consultas()));
        assert!(p.is_consultas(&p.consultas().join(".")));
        assert!(p.is_consultas(&p.state.join("consultas/")));
        #[cfg(unix)]
        {
            std::fs::create_dir_all(p.consultas()).unwrap();
            let link = tmp.path().join("enlace");
            std::os::unix::fs::symlink(&p.state, &link).unwrap();
            s.cwd = link.join("consultas");
            let cfg = holder_config(&p, &s, 80, 24).unwrap();
            assert!(has_any(&cfg.argv, &ISOLATION_OPTS), "{:?}", cfg.argv);
            assert!(!cfg.channel);
        }
        // Si la de «consultas» es un enlace (la API no la da: contesta 500), lo de la carpeta a
        // la que lleva es como cualquier otra cosa.
        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let p = paths(tmp.path());
            let other = tmp.path().join("proyecto");
            std::fs::create_dir_all(&other).unwrap();
            std::fs::create_dir_all(&p.state).unwrap();
            std::os::unix::fs::symlink(&other, p.consultas()).unwrap();
            assert!(!p.is_consultas(&other));
            assert!(p.is_consultas(&p.consultas()));
        }
        // Y otro programa en ella, tal cual.
        s.cwd = p.consultas();
        s.argv = vec!["bash".into()];
        s.claude = None;
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        assert!(cfg.argv.ends_with(&["bash".to_string()]));
        assert!(!has_any(&cfg.argv, &ISOLATION_OPTS));
    }

    #[cfg(unix)]
    #[test]
    fn stop_leaves_alone_a_process_that_only_inherited_the_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let id = "abcd1234";
        let mut stranger = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        std::fs::create_dir_all(p.pidfile(id).parent().unwrap()).unwrap();
        std::fs::write(p.pidfile(id), stranger.id().to_string()).unwrap();
        assert!(!holder_running(&p, id), "no es un guardián");
        stop(&p, Launcher::Detached, id).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let untouched = stranger.try_wait().unwrap().is_none();
        let _ = stranger.kill();
        let _ = stranger.wait();
        assert!(untouched, "stop mató a un proceso que no era de nido");
    }

    #[test]
    fn a_holder_is_told_by_its_arguments() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(holder_args(
            &args(&["/usr/bin/nido", "holder", "abcd1234"]),
            "abcd1234"
        ));
        assert!(!holder_args(
            &args(&["nido", "holder", "ffff0000"]),
            "abcd1234"
        ));
        assert!(!holder_args(&args(&["nido", "mcp"]), "abcd1234"));
        assert!(!holder_args(&args(&["nido", "serve"]), "abcd1234"));
        assert!(!holder_args(&args(&["nido", "holder"]), "abcd1234"));
        assert!(!holder_args(
            &args(&["nido", "abcd1234", "holder"]),
            "abcd1234"
        ));
    }

    /// Los argumentos de un proceso, como los ve el sistema (en Windows no se leen).
    #[cfg(unix)]
    #[test]
    fn the_arguments_of_a_process() {
        let mut child = std::process::Command::new("sleep")
            .args(["60"])
            .spawn()
            .unwrap();
        let mut got = None;
        for _ in 0..50 {
            got = crate::claude::Procfs::default().args(child.id());
            if got.as_ref().is_some_and(|a| a.len() == 2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        let got = got.unwrap();
        assert!(got[0].ends_with("sleep"), "{got:?}");
        assert_eq!(got[1], "60");
        assert_eq!(crate::claude::Procfs::default().args(u32::MAX - 1), None);
    }

    #[test]
    fn holder_names() {
        assert!(same_name("nido", "nido"));
        assert!(same_name("NIDO", "nido"));
        // Linux corta el nombre a 15 caracteres.
        assert!(same_name("nido-e5e0c9510a", "nido-e5e0c9510a0ddd90"));
        assert!(!same_name("sleep", "nido"));
        assert!(!same_name("nid", "nido"));
    }

    #[test]
    fn claude_inside_a_shell_is_typed_into_the_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let proj = p.home.join(".claude/projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sid-1.jsonl"), "{}").unwrap();
        let s = claude_session(true);
        let cfg = holder_config(&p, &s, 80, 24).unwrap();
        assert!(cfg.argv.ends_with(&["bash".to_string()]));
        // Sin leer los secretos tampoco.
        let rules: Vec<String> = guard_rules(&p).iter().map(|r| format!("'{r}'")).collect();
        let line = format!(
            "claude --disallowedTools {} --resume sid-1\r",
            rules.join(" ")
        );
        assert_eq!(String::from_utf8(cfg.initial_input.unwrap()).unwrap(), line);
    }

    /// Solo cuenta lo de este arranque (su contraseña), sea cual sea la hora de los ficheros.
    #[test]
    fn launched_goes_by_the_launch_token() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let id = "s1";
        // La nota no crea la carpeta (una sesión borrada no reaparece): la crea el guardián.
        std::fs::create_dir_all(p.session_state(id)).unwrap();
        let (mine, other) = ("a".repeat(32), "b".repeat(32));
        assert_eq!(launched(&p, id, &mine), Launched::Pending);

        // Lo de otro arranque (uno de antes, o uno a la vez que perdió) no cuenta.
        write_exit_note(&p, id, &other, "ya hay un guardián en /x");
        assert_eq!(launched(&p, id, &mine), Launched::Pending);
        std::fs::write(ready_path(&p, id), &other).unwrap();
        assert_eq!(launched(&p, id, &mine), Launched::Pending);
        // Ni una nota sin contraseña, ni pedir sin ella.
        write_exit_note(&p, id, "", "registro: roto");
        assert_eq!(launched(&p, id, &mine), Launched::Pending);
        assert_eq!(launched(&p, id, ""), Launched::Pending);

        // La suya, sí.
        write_exit_note(&p, id, &mine, "el programa terminó con el código 1\n");
        assert_eq!(
            launched(&p, id, &mine),
            Launched::Died("el programa terminó con el código 1".into())
        );
        write_exit_note(&p, id, &mine, "");
        assert_eq!(
            launched(&p, id, &mine),
            Launched::Died("el guardián terminó".into())
        );

        // Arrancada gana a la nota: el programa terminó enseguida, pero arrancó.
        std::fs::write(ready_path(&p, id), &mine).unwrap();
        assert_eq!(launched(&p, id, &mine), Launched::Ready);

        clear_launch_marks(&p, id);
        assert_eq!(launched(&p, id, &mine), Launched::Pending);
        assert_eq!(new_launch_token().unwrap().len(), 32);
        assert_ne!(new_launch_token().unwrap(), new_launch_token().unwrap());
    }
}
