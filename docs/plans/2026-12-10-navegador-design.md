# Navegadores en nido: una extensión de Chrome manejada desde las sesiones

## Qué es

Las sesiones de Claude del grupo pueden manejar uno o varios Chrome (o Edge, Brave…) de
cualquier equipo del grupo: abrir pestañas, navegar, leer la página, hacer clic, escribir,
capturar la pantalla. Es lo que hace Claude en Chrome, pero conectado a nido en vez de a la nube:

- **La extensión** (repo aparte y privado, `nido-chrome`) ejecuta las acciones en el navegador
  (CDP con `chrome.debugger` y un script de contenido). No sabe nada de sesiones ni de equipos.
- **nido** empareja la extensión, la mantiene conectada, enruta cada llamada al equipo donde está
  el navegador y expone las herramientas a las sesiones con un MCP propio, `nido-browser`.

Las herramientas se llaman y se describen igual que las de Claude en Chrome (`navigate`,
`computer`, `read_page`, `find`, `form_input`, `get_page_text`, `tabs_context_mcp`…), para que
Claude ya sepa usarlas. El código de la extensión es propio.

## Piezas

```
sesión de Claude ──stdio──▶ nido mcp-browser ──API local──▶ nido serve (equipo A)
                                                             │  canal cifrado entre equipos
                                                             ▼  (MODE_PEER, por el hub)
                                     extensión ◀──WebSocket── nido serve (equipo B)
```

1. **`nido mcp-browser`**: servidor MCP por stdio, como `nido mcp`. Lo registra
   `nido mcp-browser on|off` igual que el de nido. Se llama «nido-browser», así que las
   herramientas quedan como `mcp__nido-browser__navigate`. Va aparte del MCP de nido para que se
   pueda activar o no por separado, y porque sus herramientas no entran en la lista de las de
   nido que se permiten sin preguntar: Claude Code pide permiso como con cualquier otra.
2. **`nido serve`, ruta `/api/v1/browser`** (WebSocket, solo en loopback): aquí se conecta la
   extensión de este equipo.
3. **Entre equipos**: métodos nuevos de `MODE_PEER` (`browser_call`, `browser_wait`,
   `browser_chunk`, `browser_cancel`), con el mismo canal cifrado que ya usan `read`, `send`…

## Emparejar la extensión

- `nido browser pair` muestra un código de un solo uso (8 caracteres, 5 minutos).
- En las opciones de la extensión se pega el código. La extensión hace
  `POST /api/v1/browser/pair {code, browser_id, name}` y recibe `{token}`.
- Ese token vale **solo** para `/api/v1/browser`; no es el token de la API. nido guarda su hash
  en `browsers.json`, junto a `browser_id`, nombre, equipo y fecha.
- `nido browser ls` lista los navegadores del grupo (conectados o no); `nido browser rm <id>`
  revoca uno y cierra su conexión; `nido browser rename <id> <nombre>`.
- La web y la app los enseñan junto a los teléfonos, con «Quitar» (más adelante).

### Por qué así

Cualquier página web puede abrir un WebSocket a `127.0.0.1`. Por eso nido exige dos cosas en
`/api/v1/browser` y `/api/v1/browser/pair`:

- **Origen** `chrome-extension://<id>`, con `<id>` en la lista de extensiones permitidas
  (`browser.extensions` en la configuración; por defecto, el id publicado de nido-chrome; en
  desarrollo se añade el de «cargar descomprimida» con `nido browser allow <id>`).
- **El token** del navegador en el `hello`; en `pair`, el código de un solo uso.

Sin las dos, nido cierra con `unauthorized` y no dice cuál falló. El código de un solo uso se
invalida tras 5 intentos fallidos.

## Protocolo extensión ⇄ nido

JSON por WebSocket, un objeto por mensaje de texto.

| Dirección | Mensaje |
|---|---|
| ext → nido | `{type:"hello", browser_id, name, os, ua, version, extension_id, token}` |
| nido → ext | `{type:"welcome", group, machine, browser_id}` o `{type:"error", code:"unauthorized"}` y cierra |
| ext → nido | `{type:"tool_list", tools:[{name, description, inputSchema}]}` (tras `welcome` y cuando cambie) |
| nido → ext | `{type:"tool_call", id, session, session_name, tool, input}` |
| ext → nido | `{type:"tool_result", id, content:[{type:"text",text} \| {type:"image",data,mimeType}], is_error}` |
| nido → ext | `{type:"cancel", id}` (la sesión se interrumpió o venció el plazo) |
| nido → ext | `{type:"session_closed", session}` (se cerró o borró: puede cerrar su grupo de pestañas) |
| ext → nido | `{type:"ping"}` cada 20 s; nido contesta `{type:"pong"}` |

- Sin nada durante 60 s, nido da la conexión por muerta. El service worker MV3 se duerme: la
  extensión reconecta con espera creciente (1, 2, 4… hasta 30 s).
- Un mismo `browser_id` conectado dos veces: gana la conexión nueva y la vieja se cierra.
- `tool_result` de más de **8 MB** (base64 incluido): nido lo rechaza y devuelve un error a la
  sesión. Las capturas, mejor en JPEG.
- **Plazos** por `tool_call`: 60 s; 300 s para `computer` con esperas largas y `gif_creator`.
  Al vencer, nido manda `cancel` y devuelve un error a la sesión.
- Cada sesión tiene su propio grupo de pestañas en el navegador (titulado con `session_name`):
  la extensión solo deja a una sesión tocar las pestañas de su grupo.

## Las herramientas en las sesiones

`nido mcp-browser` publica:

- **Las del navegador**, tal como las manda la extensión en `tool_list`. nido guarda la última
  lista recibida (`browser_tools.json`, y la comparte con el grupo en la sincronización), así una
  sesión que arranca sin ningún navegador conectado ya las ve. Si llega una lista distinta
  (extensión nueva), la guarda y avisa con `notifications/tools/list_changed`.
- **Las de nido**:
  - `list_connected_browsers`: los del grupo, con id, nombre, equipo, conectado o no, y cuál es
    el elegido por esta sesión.
  - `select_browser {browser}`: elige uno para esta sesión.
  - `switch_browser {browser}`: igual, pero además lo trae al frente (manda `tool_call`
    `focus_window` a la extensión).

**Elegido por sesión** (lo guarda nido, en el registro de la sesión): si la sesión no eligió y
en el grupo solo hay uno conectado, se usa ese; si hay varios, la herramienta devuelve un error
que lista los conectados y pide `select_browser`. Si el elegido se desconecta, error claro
(«el navegador X no está conectado»), sin cambiar a otro por su cuenta.

## Lo que hace nido con algunas herramientas

La extensión no puede leer ni escribir el disco del equipo de la sesión, así que
`nido mcp-browser` (que corre junto a la sesión) adapta estas:

- **`file_upload`**: la sesión la llama con el esquema original (`{paths, ref, tabId}`, rutas
  de su equipo). `nido mcp-browser` lee los ficheros y manda a la extensión
  `{files:[{name, mimeType, data}], ref, tabId}` (base64), por `browser_put` si va a otro equipo.
  Tope de 10 MB en total. La extensión solo acepta `files`: si le llega `paths`, error.
  Dentro de `browser_batch`, `file_upload` se rechaza con un error que pide llamarla sola.
- **`computer` (`screenshot`, `zoom`) con `save_to_disk: true`**: la extensión devuelve la imagen
  como siempre; `nido mcp-browser` la guarda en el directorio temporal de nido del equipo de la
  sesión y añade al resultado un texto «Saved to <ruta>».
- **`gif_creator` con `action: "export"`**: `nido mcp-browser` añade `return_data: true` (la
  sesión no lo ve en el esquema); la extensión, además de descargarlo en el navegador, devuelve
  el GIF en base64 y nido lo guarda igual que las capturas, con «Saved to <ruta>».
- **`upload_image`**: el `imageId` lo genera la extensión (guarda las capturas unos minutos), así
  que pasa tal cual.
- **`browser_batch`**: un `tool_call` más, con plazo de 300 s.

La extensión fija su id con `key` en `manifest.json`; ese id es el permitido por defecto.
Lo que estuviera en curso cuando muere el service worker se pierde: nido lo da por vencido al
llegar el plazo.

## Llamar a un navegador de otro equipo

Un mensaje `MODE_PEER` cabe en 64 KB y el hub espera como mucho 30 s la respuesta. Una captura
no cabe y una acción puede tardar más, así que entre equipos va en trabajos:

1. `browser_call {browser_id, session, session_name, tool, input}` → el equipo B lo manda a la
   extensión y espera hasta 20 s. Si acaba: `{done:true, result}` si cabe, o
   `{done:true, job, size}` si no. Si no acaba: `{done:false, job}`.
2. `browser_wait {job}` → espera otros 20 s; misma respuesta.
3. `browser_chunk {job, offset}` → hasta 48 KB del resultado serializado. B lo guarda 2 minutos
   tras la última lectura.
4. `browser_cancel {job}` → si la sesión se interrumpe.

En el mismo equipo no hay trabajos: `nido mcp-browser` llama a la API local y esta a la
extensión directamente.

`input` grandes (`upload_image`, `file_upload`) van en trozos con el mismo mecanismo al revés
(`browser_put {job, offset, data}` antes de `browser_call`). Tope de entrada: 10 MB.

## Qué guarda nido

- `browsers.json`: navegadores emparejados en este equipo (id, nombre, hash del token, fechas).
- Sincronización del grupo: los navegadores de cada equipo (id, nombre, equipo, conectado), para
  que `list_connected_browsers` los vea todos.
- `browser_tools.json`: la última `tool_list`.
- En el registro de cada sesión: el navegador elegido.

Nada del contenido de las páginas se guarda: pasa por memoria y vuelve a la sesión.

## Errores

- Sin navegadores en el grupo: «No hay ningún navegador emparejado: instala la extensión
  nido-chrome y ejecuta `nido browser pair`».
- El equipo del navegador no responde: el mismo 502 de siempre (`NO_PEER`).
- La extensión devuelve `is_error`: se pasa tal cual a la sesión.

## Pruebas

- Unidad: protocolo (hello con y sin token u origen válidos, código de un solo uso, intentos
  fallidos, ping/pong y caducidad, segunda conexión del mismo navegador), trabajos y trozos
  (resultado que cabe, que no cabe, que tarda más de 20 s, cancelación, caducidad).
- Integración: una extensión de mentira (cliente WS en Rust) contra `nido serve`, y dos nidos
  de prueba en el mismo proceso para la llamada entre equipos, como en `tests/`.
- A mano: la extensión real en Windows, manejada desde una sesión del WSL.

## Fuera de esta primera versión

- La web y la app: ver y quitar navegadores (sí en la CLI).
- Firefox.
- Navegadores sin nido en su equipo (un teléfono, un equipo de fuera del grupo).
