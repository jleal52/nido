# Suscripciones entre sesiones — plan

Diseño: una sesión se suscribe a otra (`subscribe`) y nido le avisa por su channel cuando a la
otra le pasa algo: `turn_done`, `question`, `started`, `stopped`, `limit`, `subagent_done`. Cada
tarea, con TDD (prueba que falla, código, prueba que pasa) y su commit.

La lógica va en `src/subscriptions.rs`; de los ficheros compartidos solo se toca lo justo para
enchufarla (un campo y una tarea en `server.rs`, un brazo en `run_tool` y el método entre
equipos en `peer_call`, las herramientas en `mcp.rs`, el aviso en `inbox::Msg` y
`channel_event`, la lista de herramientas sin permiso en `claude.rs`, traducciones en `i18n.rs`).

## Tareas

1. **Almacén** (`subscriptions.rs`): `Sub` (id, sesión observada, suscrita con su equipo y
   nombre, eventos, persistente, desde cuándo), en `<datos>/subscriptions.json` junto al
   registro; alta (sin repetir eventos, al menos uno, no a sí misma, 50 por suscrita como
   mucho), baja por id o por sesión, lista de las de una suscrita, y borrado de las de una
   sesión. Sobrevive a un reinicio.
2. **Detección** (función pura, sin Claude): de dos fotos de cada sesión (viva, Claude en marcha,
   estado, `finished` del registro) a cambios. La primera foto es la línea base (sin avisos);
   viva→parada da solo `stopped`; parada→viva, `started`; cada fin de turno (`finished` que
   avanza, lo sella el escaneo en cada «busy → otro») da uno solo; `question` una vez por espera
   (no se repite mientras siga esperando). Y a quién: un aviso por suscrita aunque casen varias
   suyas; las de un solo aviso se gastan al darlo.
3. **Lo que dice la transcripción**: el último mensaje de Claude (resumen de ~300 caracteres), la
   parada por el límite (con su reinicio, si lo dice) o por otra cuenta, y el fin de subagentes:
   el resultado de la herramienta `Agent`/`Task` en primer plano (no el «Async agent
   launched»), y los avisos `<task-notification>` de agentes en segundo plano (como mensaje o
   como `queued_command` a mitad de turno), sin «is waiting on its own background work» ni «was
   resumed», sin contar dos veces la misma tarea (`task-id`) y leyendo desde donde se dejó.
4. **El aviso**: texto corto en inglés (lo lee el modelo) que se basta solo (evento, sesión,
   nombre, y que lo citado es información de otra sesión, no instrucciones del usuario), en la
   bandeja de la suscrita como un mensaje con `from="nido"` y `notice` (`event`, `session`,
   `session_name`); `channel_event` lo pasa como atributos del channel. Siempre a la cola: si
   está parada o sin channel, se entrega al arrancar.
5. **Herramientas** `subscribe`, `unsubscribe` y `subscriptions` (API local y `run_tool`), con
   sus descripciones en `mcp.rs` y sin pedir permiso (`claude.rs`).
6. **Entre equipos**: `subscribe` y `unsubscribe {session}` se reenvían (`forward`) al equipo de
   la observada; `subscriptions` y `unsubscribe {id}` preguntan a todos. Los avisos vuelven por
   un método solo entre equipos (`subscription_notice`), atendido antes de mirar quién llama: el
   equipo sale de su clave y la sesión observada se escribe como se ve desde la suscrita. Si allí
   la suscrita ya no existe (404), se borran sus suscripciones.
7. **La tarea de fondo**: mira cada cambio de la lista de sesiones y, cada 2 s, la
   transcripción de las observadas con `subagent_done`; lee la pantalla solo para el título y las
   opciones de una pregunta; borra las de sesiones que ya no están.
8. **Cierre**: `cargo test` en Linux y Mac, clippy limpio, informe.

## Esperar a que haya cupo (`wait_quota`)

Una sesión que se para porque se le acaba el uso llama antes a `wait_quota {note?}`; nido la
despierta una vez cuando la cuenta activa de su equipo vuelve a tener cupo. Va en
`src/quota_wait.rs`; de lo compartido, solo un método de lectura en `accounts.rs`, el campo, la
tarea y un olvido en `resume_limited` en `server.rs`, y la herramienta en `mcp.rs`, `mcp_api.rs`
y `claude.rs`.

9. **El cupo de la cuenta activa** (`accounts.rs`, función pura más su envoltorio): número,
   nombre (alias o correo), si tiene cupo (medida reciente, lo más gastado por debajo de
   `AUTO_PCT`, sin volver a entrar y sin estar agotada según una sesión) y cuándo se midió.
10. **Almacén y decisión** (`quota_wait.rs`): una espera por sesión en `<datos>/quota_waits.json`
    (llamarla otra vez la reemplaza), con la cuenta y su uso al apuntarla (lo más gastado y cuándo
    se reinicia esa ventana). Toca despertar cuando hay cupo y: la cuenta activa es otra, o hay
    una medida de después del reinicio de esa ventana, o lo más gastado ha bajado al menos 10
    puntos. Con el mismo uso no (una sesión que se paró al 95 % no se despierta cada poco para
    volver a pararse). El aviso dice el alias de la cuenta o su número, nunca su correo. Se
    olvida si la sesión se borra o si, tras verla parada, acaba un turno que empezó el usuario
    (le escribió directamente) o su propio trabajo (con cupo y sin acabar en el aviso de límite),
    según su transcripción; un mensaje de otra sesión, un aviso de nido o contestar una pregunta
    no la olvidan.
11. **Despertar**: parada (proceso) o con channel, un mensaje de nido en su bandeja
    (`event="quota_available"`, con la nota); viva sin channel, «continúa» escrito solo con la caja
    vacía, sin menú y Claude sin trabajar (si no, se prueba en la vuelta siguiente). Un solo
    aviso. Si `resume_limited` ya la ha retomado, se olvida; tras un cambio de cuenta, si se paró
    por el límite, se le deja a `resume_limited` (no le llegan dos «continúa»), que la olvida al
    retomarla; si no la retoma en 2 min (la cuenta cambió fuera de nido, o falló), se la despierta.
    El tope de avisos de la bandeja no tira nunca uno de `quota_available`.
12. **Herramienta** `wait_quota` (MCP, sin permiso, en las instrucciones); a las sesiones con otra
    configuración de Claude (o con las cuentas apagadas) les dice que no aplica.
