# Navegadores en nido: una extensión de Chrome manejada desde las sesiones

## Qué es

Las sesiones de Claude del grupo pueden manejar uno o varios Chrome (o Edge, Brave…): abrir
pestañas, navegar, leer la página, hacer clic, escribir, capturar la pantalla. Es lo que hace
Claude en Chrome, pero conectado a nido en vez de a la nube:

- **La extensión** (repo aparte y privado, `nido-chrome`) ejecuta las acciones en el navegador
  (CDP con `chrome.debugger` y un script de contenido). No sabe nada de sesiones ni de equipos.
- **nido** empareja la extensión, la mantiene conectada, enruta cada llamada al equipo donde está
  emparejado el navegador y expone las herramientas a las sesiones con un MCP propio,
  `nido-browser`.

El navegador **no necesita nido en su equipo**: llega a nido por internet, por el hub y el canal
cifrado, igual que la web de nido (que es otro navegador emparejado). Si nido está en su equipo
(o en su red), prueba antes el mismo canal cifrado sin hub, directo por `/api/v1/e2e`.

La extensión tiene un id fijo, `hdhakgigeopmjfmcnnnebkhgdplffnbi` (para instalarla y
reconocerla; nido no lo comprueba: la seguridad la dan el canal cifrado y el token).

Las herramientas se llaman y se describen igual que las de Claude en Chrome (`navigate`,
`computer`, `read_page`, `find`, `form_input`, `get_page_text`, `tabs_context_mcp`…), para que
Claude ya sepa usarlas. El código de la extensión es propio.

## Piezas

```
sesión de Claude ──stdio──▶ nido mcp-browser ──API local──▶ nido serve (equipo A)
                                                             │  canal cifrado entre equipos
                                                             ▼  (MODE_PEER, por el hub)
 extensión ──Noise (MODE_CONNECT_WEB) + túnel──▶ nido serve (equipo B), /api/v1/browser
           (directo por ws://<dir>/api/v1/e2e, o por el hub)
```

1. **`nido mcp-browser`**: servidor MCP por stdio. `nido mcp-browser on|off` decide si las
   sesiones de Claude que arranquen desde entonces lo llevan. Se llama «nido-browser», así que
   las herramientas quedan como `mcp__nido-browser__navigate`. Va aparte del MCP de nido para que
   se pueda activar o no por separado, y porque sus herramientas no entran en la lista de las de
   nido que se permiten sin preguntar: Claude Code pide permiso como con cualquier otra.
2. **`nido serve`, ruta `/api/v1/browser`** (WebSocket): aquí llega la extensión, siempre por el
   túnel del canal cifrado, sea por el hub o directo.
3. **Entre equipos**: métodos nuevos de `MODE_PEER` (`browser_list`, `browser_tools`,
   `browser_call`, `browser_wait`, `browser_chunk`, `browser_cancel`, `browser_put`,
   `browser_session_closed`), con el mismo canal cifrado que ya usan `read`, `send`…

## Emparejar la extensión

Exactamente como la web de nido:

- `nido browser pair [--name N]` da un código de emparejar de un solo uso con el mismo formato que
  el de `nido pair` (`nido://pair?k=…&s=…&x=…&h=…&n=…`: clave de nido, secreto, caducidad, hub e
  id de nido en el hub; sin hub, sin `h` ni `n`) y además `&l=<b64url de un JSON ["ws://…", …]>`:
  dónde escucha este nido (`ws://127.0.0.1:<puerto>` con el puerto real de `nido serve`, y las
  direcciones directas de LAN/VPN si las hay), sin ruta. Vale 10 minutos. Es un emparejamiento aparte del de los teléfonos
  (los dos pueden estar abiertos a la vez) y está marcado de **alcance «browser»**: el alcance lo
  fija nido por el emparejamiento abierto, nunca el cliente.
- En las opciones de la extensión se pega el código. La extensión hace el emparejamiento web
  (`MODE_PAIR_WEB`, Noise IKpsk1 con AES-GCM) mandando `{"name", "push": null}`, y recibe lo
  mismo que la web (`token`, `push_key`, `name`, `hub`, `nido`, `group`).
- nido apunta el dispositivo en su registro de dispositivos con `scope: "browser"`, pero en su
  propio fichero, `browsers.json` (no en `phones.json`: un nido de antes, que no sabe de
  alcances, lo vería como un teléfono con acceso total). Los que hubiera en `phones.json` se
  pasan al cargar. Al navegador no se le da clave de avisos (`push_key`) ni la cuenta.
- Si se vuelve a emparejar con la misma clave, la entrada vieja sale: si era navegador, de baja
  en el grupo y fuera su conexión; si era teléfono, deja de ser dispositivo del grupo (como al
  quitarlo, con la rotación de la clave del tablero). Con `--name`, ese nombre; si no, el que mande la extensión.
- **Vía local primero**: la extensión prueba cada dirección de `l` como `ws://<dir>/api/v1/e2e`
  (el mismo WebSocket que usa el hub para entregar el canal, que ya admite los modos web 3 y 4
  con AES-GCM) y, si ninguna contesta, el hub (`wss://<hub>/v1/app?nido=<n>`). Los bytes son los
  mismos por los dos caminos, el emparejamiento incluido; el alcance «browser» se aplica igual.
- Para conectar: `MODE_CONNECT_WEB` con `{"push": null}` y, por el túnel de flujos
  (`FRAME_OPEN/DATA/CLOSE`), un WebSocket a `/api/v1/browser` con `Authorization: Bearer <token>`
  (el del emparejamiento), como hace la web con la API.
- `nido browser ls` lista los navegadores del grupo (conectados o no); `nido browser rm <id>`
  quita uno (deja de poder entrar y se cierra su conexión); `nido browser rename <id> <nombre>`.
  `nido phones` los enseña también, con su tipo, y `nido phones rm` los quita igual.
- La web y la app los enseñan junto a los teléfonos, con «Quitar» (más adelante).

### Seguridad

- La identidad del navegador es su clave Noise (la del emparejamiento) y su token, como cualquier
  dispositivo. No hay comprobación de `Origin` ni lista de extensiones permitidas: no hace falta,
  porque nada entra sin pasar por el canal cifrado o sin el token.
- **Alcance**: con el token de un dispositivo «browser» solo se llega a `GET /api/v1/browser`;
  cualquier otra ruta de la API da 403. Y no depende del token: los flujos del túnel de un
  dispositivo «browser» no van a la escucha interna de la API sino a otra aparte (loopback,
  puerto efímero) cuyo router solo tiene `GET /api/v1/browser`. Por ellos no se llega a nada
  más, lleven el token que lleven o ninguno (con `--no-auth`, a `/api/v1/e2e`, o con peticiones
  encadenadas en la misma conexión). Fuera del túnel, el token de un navegador tampoco abre nada
  más. Y `/api/v1/browser` solo admite el token de un dispositivo
  «browser» (ni el de la consola ni el de un teléfono).
- Un navegador queda **en el nido con el que se emparejó**: no entra en la lista de dispositivos
  del grupo (la que deja a un teléfono entrar por cualquier equipo), así que otro equipo del grupo
  no le abre el canal. Los demás equipos lo usan a través de ese nido (`MODE_PEER`).

### El id del navegador

El `browser_id` de nido es el id de su dispositivo (el de `phones.json`, el que enseñan `nido
browser ls` y `list_connected_browsers`). Va en el `welcome`. El `browser_id` que manda la
extensión en el `hello` es solo informativo (no se usa para nada): la identidad la da la clave.
Si se vuelve a emparejar, el id cambia (como un teléfono), y una sesión que lo tuviera elegido
tiene que elegirlo otra vez. El nombre es el del emparejamiento o el de `nido browser rename`; el
`name` del `hello` no lo cambia.

## Protocolo extensión ⇄ nido

JSON por el WebSocket, un objeto por mensaje de texto.

| Dirección | Mensaje |
|---|---|
| ext → nido | `{type:"hello", browser_id, name, os, ua, version}` |
| nido → ext | `{type:"welcome", group, machine, browser_id}` o `{type:"error", code:"unauthorized"}` y cierra |
| ext → nido | `{type:"tool_list", tools:[{name, description, inputSchema}]}` (tras `welcome` y cuando cambie) |
| nido → ext | `{type:"tool_call", id, session, session_name, tool, input}` |
| ext → nido | `{type:"tool_result", id, content:[{type:"text",text} \| {type:"image",data,mimeType}], is_error}` |
| nido → ext | `{type:"cancel", id}` (la sesión se interrumpió o venció el plazo) |
| nido → ext | `{type:"session_closed", session}` (se borró: puede cerrar su grupo de pestañas) |
| ext → nido | `{type:"ping"}` cada 20 s; nido contesta `{type:"pong"}` |

- `welcome`: `machine` es el nombre del equipo de nido; `group`, los equipos del grupo
  (`[{id, name}]`); `browser_id`, el id de nido de este navegador.
- `unauthorized` sale si el navegador se quita mientras está conectado (`nido browser rm`). Un
  token que no vale ni llega al WebSocket: la API contesta 401/403 antes. Un `hello` que no lo
  es (o que no llega en 60 s): `{type:"error", code:"bad_hello"}` y cierra.
- `session` es la dirección de la sesión en el grupo (`<id del equipo en el hub>/<id>`), única en
  todo el grupo: la clave del grupo de pestañas.
- Sin nada durante 60 s, nido da la conexión por muerta. El service worker MV3 se duerme: la
  extensión reconecta con espera creciente (1, 2, 4… hasta 30 s).
- Un mismo navegador conectado dos veces: gana la conexión nueva y la vieja se cierra; lo que
  estuviera en curso por la vieja falla.
- Por el túnel, los mensajes grandes del WebSocket van troceados en tramas de unos 64 KB (es un
  flujo TCP): no hay tope del túnel. `tool_result` de más de **8 MB** (base64 incluido): nido lo
  rechaza y devuelve un error a la sesión (la conexión sigue). Las capturas, mejor en JPEG.
- **Plazos** por `tool_call`: 60 s; 300 s para `computer` con `action: "wait"`, `gif_creator` y
  `browser_batch`. Al vencer, nido manda `cancel` y devuelve un error a la sesión.
- Cada sesión tiene su propio grupo de pestañas en el navegador (titulado con `session_name`):
  la extensión solo deja a una sesión tocar las pestañas de su grupo.

## Las herramientas en las sesiones

`nido mcp-browser` publica:

- **Las del navegador**, tal como las manda la extensión en `tool_list` (con los retoques de
  esquema de abajo). nido guarda la última lista de cada navegador suyo (`browser_tools.json`) y
  en la sincronización del grupo va su huella; la lista entera se pide al equipo que la
  tiene (`browser_tools`, a trozos), porque el estado del grupo viaja en un solo mensaje de 64 KB
  y la lista no cabe con holgura. Así una sesión que arranca sin ningún navegador conectado ya
  las ve. Si llega una lista distinta, se guarda y `nido mcp-browser` avisa con
  `notifications/tools/list_changed`.
- La lista se comprueba al llegar (y al traerla de otro equipo): hasta 64 herramientas y 256 KB,
  nombres `[a-z0-9_]{1,64}` sin repetir, `inputSchema` objeto, y la versión del `hello` de 1 a 4
  números de menos de 65 536, como las de Chrome (`0.1.0`); si no, no se publica (el navegador
  sigue funcionando).
- Cada navegador tiene su huella en el grupo (hash, hora, versión, su id y su equipo): la de su
  última lista, sea de la versión que sea. La que vale para todos sale de las de los navegadores
  **vivos**: la de versión mayor; a igual versión, la que llegó antes (otro navegador solo la
  quita con una versión mayor). Es una función del estado del grupo, así que todos los equipos
  eligen la misma sin depender del orden en que les llegan las cosas. Al quitar un navegador
  (aquí o desde otro equipo) su huella y su lista salen, y vale la de otro vivo, o ninguna.
  Cuando el dueño de la que vale vuelve con otra versión, cuenta su lista nueva: si es menor
  que la de otro navegador vivo, pasa a valer la de ese (no se puede fijar «la del dueño»
  y a la vez que todos los equipos lleguen a la misma). Lo traído de otro equipo tiene que
  cuadrar con la huella anunciada.
  Ojo: «vivo» es «emparejado», no «conectado». Un navegador olvidado (desinstalada la
  extensión, o el perfil borrado) con una versión mayor sigue imponiendo su lista hasta que se
  quita con `nido browser rm`.
- **Las de nido**:
  - `list_connected_browsers`: los del grupo, con id, nombre, equipo, conectado o no, y cuál es
    el elegido por esta sesión.
  - `select_browser {browser}`: elige uno para esta sesión (por id o por nombre).
  - `switch_browser {browser}`: igual, pero además lo trae al frente (manda `tool_call`
    `focus_window` a la extensión). `focus_window` es interna: no se publica a la sesión.

**Elegido por sesión** (lo guarda nido, en el registro de la sesión): si la sesión no eligió y
en el grupo solo hay uno conectado, se usa ese; si hay varios, la herramienta devuelve un error
que lista los conectados y pide `select_browser`. Si el elegido se desconecta, error claro
(«el navegador X no está conectado»), sin cambiar a otro por su cuenta.

## Lo que hace nido con algunas herramientas

La extensión no puede leer ni escribir el disco del equipo de la sesión, así que
`nido mcp-browser` (que corre junto a la sesión) adapta estas:

- **`file_upload`**: la sesión la llama con el esquema original (`{paths, ref, tabId}`, rutas
  de su equipo; si la extensión publica `files`, nido lo enseña como `paths`). `nido
  mcp-browser` lee los ficheros y manda a la extensión `{files:[{name, mimeType, data}], ref,
  tabId}` (base64). Tope de 10 MB en total. No lee lo que ningún Claude de nido puede leer (el
  token, los secretos, el registro, los dispositivos). La extensión solo acepta `files`: si le
  llega `paths`, error. Dentro de `browser_batch`, `file_upload` se rechaza con un error que pide
  llamarla sola.
- **`computer` (`screenshot`, `zoom`) con `save_to_disk: true`**: la extensión devuelve la imagen
  como siempre; `nido mcp-browser` la guarda en un directorio privado de nido del equipo de la
  sesión y añade al resultado un texto «Saved to <ruta>».
- **`gif_creator` con `action: "export"`**: `nido mcp-browser` añade `return_data: true` (se quita
  del esquema que ve la sesión); la extensión, además de descargarlo en el navegador, devuelve el
  GIF en base64 (un `content` de tipo `image` con `mimeType: "image/gif"`) y nido lo guarda igual
  que las capturas, con «Saved to <ruta>».
- **`upload_image`**: el `imageId` lo genera la extensión (guarda las capturas unos minutos), así
  que pasa tal cual.
- **`browser_batch`**: un `tool_call` más, con plazo de 300 s.

Lo que estuviera en curso cuando muere el service worker se pierde: nido lo da por vencido al
llegar el plazo.

## Llamar a un navegador de otro equipo

Un mensaje `MODE_PEER` cabe en 64 KB y el hub espera como mucho 30 s la respuesta. Una captura
no cabe y una acción puede tardar más, así que entre equipos va en trabajos. El id del trabajo lo
pone el equipo que llama (A), y B lo guarda junto con quién lo pidió:

1. Si `input` es grande (`upload_image`, `file_upload`): `browser_put {job, offset, data}` en
   trozos (base64 de hasta 36 KB) antes de `browser_call`. Tope de entrada: 10 MB.
2. `browser_call {job, browser_id, session, session_name, tool, input?}` → B lo manda a la
   extensión y espera hasta 20 s. Si acaba: `{done:true, result}` si cabe, o
   `{done:true, size}` si no. Si no acaba: `{done:false}`.
3. `browser_wait {job}` → espera otros 20 s; misma respuesta. Si se perdió la respuesta de
   `browser_call`, A sigue con `browser_wait` (nunca repite `browser_call`: un clic no se repite).
4. `browser_chunk {job, offset}` → hasta 36 KB del resultado serializado, en base64 (unos 48 KB:
   cabe en la respuesta). B lo guarda 2 minutos tras la última lectura.
5. `browser_cancel {job}` → si la sesión se interrumpe.

Los trozos van en base64 y no como texto: el texto JSON escapado no tiene tope y un corte podría
partir un carácter UTF-8.

B guarda para cada equipo como mucho 16 trabajos, 4 subidas a medias y 32 MB (96 MB entre
todos); si no cabe, contesta 429. Lo olvidado se limpia cada 30 s.

`session` lo pone B con el id de A en el grupo (`<id de A>/<id de la sesión>`), no lo que diga A.

En el mismo equipo no hay trabajos: `nido mcp-browser` llama a la API local y esta a la
extensión directamente.

Además:

- `browser_list {}` → los navegadores de B con `connected` (para `list_connected_browsers` y
  `nido browser ls`: lo conectado se pregunta en vivo, no se sincroniza).
- `browser_tools {job?}` → la lista de herramientas de B, con el mismo mecanismo de trabajos y
  trozos si no cabe.
- `browser_session_closed {session}` → al borrar una sesión, a cada equipo con un navegador que
  usó: B manda `session_closed` a sus navegadores.

## Qué guarda nido

- `browsers.json`: los navegadores, como dispositivos con `scope: "browser"` (id, nombre, clave,
  token, fecha).
- Sincronización del grupo: los navegadores de cada equipo (id, nombre, equipo; con hora y
  bajas, como lo demás del grupo) y la huella de la última lista de herramientas.
- `browser_tools.json`: la última `tool_list` de cada navegador de aquí y la que vale ahora.
- En el registro de cada sesión: el navegador elegido.
- Las capturas y GIF con `save_to_disk`/`export`, en un directorio privado de nido del equipo de
  la sesión (`<state>/browser`, 0700, comprobado que es un directorio nuestro y no un enlace), un
  día; la limpieza solo borra sus `screenshot-*` y `gif-*`.

Nada del contenido de las páginas se guarda de otro modo: pasa por memoria y vuelve a la sesión.

## Errores

- Sin navegadores en el grupo: «No hay ningún navegador emparejado: instala la extensión
  nido-chrome y ejecuta `nido browser pair`».
- El equipo del navegador no responde: el mismo 502 de siempre (`NO_PEER`). Si este equipo no
  está conectado al hub, la llamada a un navegador de otro equipo falla al momento («no está
  conectado: …»). Con hub, un navegador elegido se llama siempre directamente (un fallo
  pasajero de su equipo no lo deja sin usar: el trabajo ya reintenta).
- La extensión devuelve `is_error`: se pasa tal cual a la sesión.

## Encendido

`nido mcp-browser` va **apagado por defecto** (`nido mcp-browser on` lo enciende, con la marca
`<config>/mcp-browser-on`): encendido, cada sesión de Claude carga todas las herramientas del
navegador. Se añade al lanzar la sesión con `--mcp-config <state>/mcp-browser.json` (no con
`claude mcp add`: así no se toca la configuración de Claude del usuario y vale con `NIDO_HOME`);
no va en la sesión «consultas» de la voz (aislada) ni en un Claude escrito dentro de una shell.

## Pruebas

- Unidad: alcance del token (solo `/api/v1/browser`), emparejamiento marcado, protocolo (hello,
  ping/pong y caducidad, segunda conexión del mismo navegador, tope de 8 MB, plazos), trabajos y
  trozos (resultado que cabe, que no cabe, que tarda más de 20 s, cancelación, caducidad).
- Integración: una extensión de mentira (cliente WS en Rust) contra `nido serve`, y dos nidos
  de prueba en el mismo proceso para la llamada entre equipos, como en `tests/`.
- A mano: la extensión real en Windows, manejada desde una sesión del WSL.

## Fuera de esta primera versión

- La web y la app: ver y quitar navegadores (sí en la CLI).
- Firefox.

## Decisiones al implementarlo

- La extensión manda 17 herramientas y `focus_window`; nido publica las 17 (con los retoques de
  arriba) más las 3 suyas.
- El `l` va sin ruta (`ws://<dir>`): la extensión añade `/api/v1/e2e`.
- `nido browser pair` espera, tras enseñar el código, a que aparezca el navegador nuevo (o a que
  caduque) y lo dice; Ctrl+C deja de esperar sin anular el código.
- Una sesión remota llega a la extensión como `<id de A en el hub>/<id>`; la propia del equipo
  del navegador, con el id en el hub de ese equipo.
- `browser_batch` con `file_upload` dentro se rechaza si en cualquier nivel de su entrada hay un
  `tool`, `name` o `action` que valga `file_upload`; `gif_creator` exportado se guarda en disco y no vuelve al modelo (solo la ruta).

## Preguntas abiertas para la extensión

- El esquema exacto de `browser_batch` (para rechazar `file_upload` dentro): se asume
  `{actions:[{tool, input}]}` y también se mira `name`/`args`.
