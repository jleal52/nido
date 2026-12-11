# Secretos para el navegador

## Qué es

Una sesión de Claude puede escribir un secreto (una contraseña, un usuario, un código de un solo
uso) en un campo de una página del navegador **sin que la conversación vea nunca su valor** ni
pueda sacarlo. La sesión solo dice qué secreto (`secret: "<nombre>"`) y en qué campo; nido pide
al usuario el valor (la primera vez) y su aprobación para ese sitio y ese tipo de campo, lo cifra
para la extensión y la extensión lo escribe en la página.

Va aparte de los secretos de siempre (la herramienta `secret` del MCP de nido y
`nido secrets`): un secreto normal nunca va al navegador y uno de navegador nunca da un fichero.

## Piezas

```
sesión ──fill_secret──▶ nido mcp-browser ──API local──▶ nido serve (equipo de la SESIÓN)
                                                           │ 1. secret_target ──▶ extensión
                                                           │ 2. pregunta al usuario (web/app)
                                                           │ 3. sella con la clave de la extensión
                                                           │ 4. fill_secret {sealed} ──▶ extensión
```

- El almacén de secretos de navegador y la pregunta al usuario están en el **equipo de la
  sesión**. Si el navegador está en otro equipo, el sobre sellado va por el trabajo `MODE_PEER`
  de siempre (`browser_call`): el equipo del navegador nunca ve el valor en claro y no hace falta
  repartir secretos entre equipos.
- El sellado y todo lo demás lo hace `nido serve`, nunca el proceso `nido mcp-browser` de la
  sesión: la sesión no ve ni el valor ni el sobre.

## 1. La herramienta de la sesión: `fill_secret`

La publica nido (como `select_browser`), no la extensión:

```
fill_secret {tabId: number, ref?: string, coordinate?: [x, y], secret: string}
```

- `ref` o `coordinate`, uno de los dos (como `form_input`/`computer`).
- `secret`: el nombre, `[a-z0-9_-]{1,64}`.
- La respuesta solo dice si se escribió, sin el valor: `Wrote secret «github» into the password
  field of https://login.example.com.` (o un error).
- Va al navegador que tenga elegido la sesión, como las demás herramientas.
- Espera lo que haga falta para que el usuario conteste (hasta 15 min): `nido mcp-browser` le da
  a esta llamada **20 min** de plazo (las demás tienen 400 s).

Lo que la sesión no puede hacer (lo comprueba `nido serve`, en la entrada de las sesiones; por
`MODE_PEER` sí se aceptan, porque los manda el nido del otro equipo):

- Llamar a `secret_target`, ni a `fill_secret` de la extensión (el `fill_secret` de la sesión es
  el de nido).
- Meter cualquiera de los dos dentro de `browser_batch`.

Si la extensión los anuncia en su `tool_list`, nido no los publica a la sesión.

## 2. Paso interno 1: `secret_target`

nido manda a la extensión, con la sesión de siempre en el `tool_call`:

```
{type:"tool_call", id, session, session_name, tool:"secret_target", input:{tabId, ref | coordinate}}
```

La extensión contesta con un `tool_result` normal cuyo **único texto es un JSON**:

```
{type:"tool_result", id, is_error:false, content:[{type:"text", text:"{…}"}]}

{
  "origin": "https://login.example.com",      // el del documento que contiene el campo
  "url": "https://login.example.com/session",
  "top_origin": "https://www.example.com",    // el de la pestaña (igual que origin si no hay iframe)
  "top_url": "https://www.example.com/",
  "title": "Iniciar sesión",
  "field": {
    "tag": "input", "type": "password", "name": "pass", "id": "pw",
    "autocomplete": "current-password", "label": "Contraseña",
    "kind": "password"                         // "password" | "username" | "otp" | null
  }
}
```

- `kind`:
  - `"password"`: `input type=password`.
  - `"username"`: `input` `text` o `email` con un `autocomplete` que incluya `username` o `email`.
  - `"otp"`: `autocomplete=one-time-code`.
  - `null`: cualquier otro.
- Errores, con `is_error:true` y un texto: la pestaña no es de la sesión, la pestaña está
  «manchada», el campo no se puede editar… nido se los pasa a la sesión tal cual (en este paso
  todavía no hay valor que se pueda colar).
- nido rechaza **sin preguntar al usuario**:
  - `kind` null.
  - `origin` que no sea `https://…` o `http://…` (p. ej. `null`, `file:`, `chrome-extension:`).
  - `url` que no sea de `origin` (no empieza por `origin` seguido de `/`, `?`, `#` o nada).
  - `top_origin` que no sea `https://…` o `http://…` (si no viene, vale `origin`; si no viene
    `top_url`, vale `url`).
  - JSON que no se entiende.
- Para enseñarlo, nido recorta: `url`/`top_url` a 2048 caracteres, `title` y `label` a 200.

## 3. El almacén y la pregunta al usuario

### Almacén

- En `<state>/secrets/navegador/`, dentro de la carpeta protegida de secretos (0700; las
  reglas de permisos que pone nido impiden que Claude la lea o la toque con sus herramientas,
  pero no a un programa que lance a propósito: ver «Modelo de amenazas»). Ni `secret` ni `nido secrets` la ven: sus nombres
  van a `equipo/` y `sesiones/`.
- Un fichero por secreto, `<nombre>.json` (0600, escrito entero o nada):

  ```
  {"name": "github", "value": "…", "at": 1765400000000,
   "approvals": [{"browser": "k3j9x2qa", "machine": "<clave del equipo, base64>",
                  "identity": "<b64url de sha256 de la clave estática>",
                  "origin": "https://login.example.com",
                  "top_origin": "https://www.example.com",
                  "kind": "password", "at": 1765400000000}]}
  ```

- Una aprobación es **(navegador, equipo, identidad, origen, top_origin, tipo)**:
  - `browser`: el id de nido del navegador.
  - `machine`: el equipo en el que está emparejado (su clave pública, como `Member::key`).
  - `identity`: b64url (sin relleno) del sha256 de la **clave estática Noise** con la que se
    emparejó la extensión (la de `Phone.key`). No cambia al reconectar. No es la `secret_key`
    del `hello`, que cambia cada vez que arranca el service worker.
  - `origin`: el del documento del campo; `top_origin`: el de la pestaña.
  - `kind`: el tipo de campo.
- Si cualquiera de los seis no cuadra, se pregunta otra vez, como si fuera nuevo (solo la
  aprobación si el secreto ya existe). En particular:
  - un navegador nuevo, o el mismo reemparejado (con otro id), siempre pregunta;
  - el mismo id en otro equipo, o con otra clave, también;
  - el mismo campo dentro de otra página (otro `top_origin`), también.
- Si no fuera por navegador, una sesión (que tiene el token principal y puede hacer
  `nido browser pair`) podría emparejar una extensión falsa con su propia clave, decir un
  origen ya aprobado y recibir el valor sellado para ella, sin que nadie preguntara.
- En el grupo, el id de un navegador no puede cambiar de equipo: al juntar estados
  (`merge`), una entrada de `browsers` con un id que ya existe y otro `machine` se ignora y se
  apunta en el registro.
- No caduca: sale con `nido browser secrets rm` o `forget`. Las de un navegador quitado
  (`nido browser rm`) quedan sin efecto: su id no vuelve.

### Cuándo se pregunta

Con el `secret_target` ya comprobado:

| Situación | Qué pasa |
|---|---|
| El secreto existe y (navegador, equipo, identidad, origin, top_origin, kind) está aprobado | Sin preguntar: se sella y se escribe. |
| El secreto existe y eso no está aprobado | Se pide **solo la aprobación**. |
| El secreto no existe | Se pide **el valor y la aprobación**. |
| El usuario rechaza | Error: `the user did not approve «github» for https://login.example.com`. |
| Nadie contesta en 15 min | Error: `no answer within 15 minutes`. |
| No hay teléfono ni web emparejados | Error, sin preguntar (como `secret`). |

- Una pregunta en curso por sesión. Si en este equipo ya hay otra en curso para el mismo
  secreto, la segunda falla al momento: `«github» is already waiting for the user; try again
  when that ends`.
- Si la sesión cancela la llamada o se cierra, la pregunta desaparece.

### Lo que ven la web y la app

En la `SessionView` de la sesión que pide (`GET /api/v1/sessions`, lo de siempre), un campo
nuevo, aparte de `secret`:

```
"browser_secret": {
  "id": "q1w2e3r4",                  // el de la pregunta, para contestar
  "name": "github",
  "new": true,                        // true: el secreto no existe y hay que teclear el valor
  "url": "https://login.example.com/session",
  "origin": "https://login.example.com",
  "top_url": "https://www.example.com/",   // solo si top_origin ≠ origin
  "title": "Iniciar sesión",
  "field": {"kind": "password", "label": "Contraseña"},
  "browser": {"id": "k3j9x2qa", "name": "Chrome del portátil", "machine": "mac",
              "paired_at": 1765300000000},   // cuándo se emparejó (ms)
  "first": true,                      // ese navegador aún no ha recibido ningún secreto aprobado
  "session": {"id": "aaaa1111", "name": "deploy", "machine": "wsl"},
  "since": 1765400000000,
  "until": 1765400900000             // since + 15 min
}
```

- `first`: `true` si ningún secreto tiene una aprobación para ese navegador (mismo id, mismo
  equipo y misma identidad): nunca ha recibido un secreto aprobado, o se le quitaron todas con
  `rm`/`forget`.
- Que el origen sea `http://` no va en ningún campo: la web y la app lo ven en `origin` (y en
  `top_url`).

Y un aviso al móvil, como el de `secret`:

- Título: `🔑 <nombre de la sesión> (<equipo>)`.
- Texto: `pide «github» para https://login.example.com`.

**El diálogo** (texto propuesto; en inglés, el equivalente):

> **Secreto para el navegador**
>
> La sesión **deploy** (equipo **wsl**) quiere escribir el secreto **github** en un campo de
> **contraseña** («Contraseña») de:
>
> **https://login.example.com/session**
> Origen: https://login.example.com
> Dentro de: https://www.example.com/ *(solo si `top_url` viene)*
> Página: «Iniciar sesión»
> Navegador: Chrome del portátil (mac), emparejado hace 3 días
>
> *(destacado, si `paired_at` es de hace menos de 24 h)* **Este navegador se emparejó hace
> 5 minutos. Si no lo emparejaste tú, rechaza.**
>
> *(destacado, si `first`)* **Es la primera vez que este navegador recibe un secreto.**
>
> *(destacado, si `origin` o `top_url` empieza por `http://`)* **Esta página no usa https: el
> secreto viajará sin cifrar por la red.**
>
> *(solo si `new`)* Este secreto aún no existe: escribe su valor. [campo de contraseña]
>
> Si apruebas, nido lo escribirá en los campos de **contraseña** de **https://login.example.com**
> **en este navegador** sin volver a preguntar. Claude no verá el valor.
>
> [Rechazar] [Aprobar]

Tipos de campo para enseñar: `password` → «contraseña», `username` → «usuario», `otp` →
«código de un solo uso».

**Cómo se contesta**, al nido del equipo de la sesión, como el `secret` de siempre:

```
POST /api/v1/sessions/{id}/browser-secret
{"ask": "q1w2e3r4", "approve": true, "value": "…"}   // value solo si new
{"ask": "q1w2e3r4", "approve": true}                 // si no es new
{"ask": "q1w2e3r4", "reject": true}
```

- Solo con el token de un teléfono o una web emparejados (alcance completo): ni con el token
  principal (que tienen las sesiones) ni con el de un navegador. Si no, 403.
- Y solo si ese dispositivo se emparejó (en este equipo) **antes de que se creara la pregunta
  y hace al menos 1 hora**. Si no, 403 con el texto fijo `this device is too new to approve`
  (`este dispositivo es demasiado nuevo para aprobar`). Lo que cuenta es su `added` en **este**
  equipo (el de la sesión): un teléfono emparejado en otro equipo del grupo, la primera vez que
  entra en este, también espera aquí su hora, aunque en el otro lleve meses.
- Respuestas (el cuerpo de error es `{"error": "<texto>"}`, como en el resto de la API):
  - 200 `{"ok": true}`.
  - 400: petición no válida; falta el valor (si `new`); sobra el valor (si no `new`); valor vacío
    o de más de 16 KB.
  - 403: no es un dispositivo (`only a paired phone or browser can answer a secret`), o es demasiado
    nuevo (`this device is too new to approve`).
  - 409: se mandó un valor y el secreto ya existe (`the secret already exists`): no se pisa el
    valor que había ni se descarta en silencio. La pregunta se cierra con ese error.
  - 404: la pregunta ya no espera respuesta (otro dispositivo contestó, se canceló o caducó). La
    web y la app cierran el diálogo.
- Los errores son textos fijos: nunca citan el valor.

### CLI

`nido browser secrets` (por la API local, `GET/DELETE /api/v1/browser-secrets…`). Nunca enseña
valores:

- `ls`: nombre y sus aprobaciones (navegador, origen y tipo).
- `rm <nombre>`: borra el secreto y todas sus aprobaciones.
- `forget <nombre> <origen>`: quita las aprobaciones de ese origen, en todos los navegadores y
  de todos los tipos.

### Avisos de dispositivos y equipos nuevos

nido manda un aviso a los teléfonos del usuario (normal, no urgente). **Avisa cada equipo**,
no solo el que empareja: así, una sesión de un equipo no puede emparejar algo sin que lo
cuenten también los demás.

| Cuándo | Quién avisa | Título | Texto |
|---|---|---|---|
| Se empareja un navegador (`nido browser pair` termina bien) | su equipo (los navegadores no son del grupo) | `Navegador emparejado` | `<nombre> en <equipo>` |
| Se empareja un teléfono o una web (se consume un `POST /api/v1/pair`, `MODE_PAIR` y `MODE_PAIR_WEB`) | el equipo en el que se empareja | `Dispositivo emparejado` | `<nombre> en <equipo>` |
| Llega del grupo (al juntar estados: sincronización o invitación) un teléfono o una web que este equipo no conocía | cada equipo, al enterarse | `Dispositivo emparejado` | `<nombre> en <equipo en el que se emparejó>` (solo `<nombre>` si lo apuntó un nido de antes) |
| Llega del grupo (sincronización, o entra con una invitación nuestra) un equipo que este no conocía | cada equipo, al enterarse | `Equipo nuevo en el grupo` | `<nombre>` |
| Este equipo se une a un grupo (`nido group join`) | el que se une, una vez (no uno por cada equipo y dispositivo que trae el grupo) | `Este equipo se ha unido a un grupo` | `con <nombres de los otros equipos>` |

- «No conocía» es: no estaba vivo en su grupo antes de juntar. Lo que ya conocía (aunque
  llegue más nuevo o renombrado) no avisa, ni lo que carga del disco al arrancar.
- Para el «en <equipo>» de los otros, el dispositivo del grupo lleva ahora `machine` (la clave
  del equipo en el que se emparejó; campo nuevo y opcional del estado del grupo).
- **No se pierden**: si no se puede mandar (no hay hub o no hay teléfono con avisos), se guarda
  en `<state>/avisos-pendientes.json` y sale en cuanto se pueda (al conectar con el hub y cada
  minuto). Como mucho 20 (se van los más viejos) y caducan a los 7 días.
- Los avisos van en español, como los demás de nido.

## 4. El sellado

### La clave de la extensión

En el `hello`, la extensión manda:

```
"secret_key": {"alg": "x25519-hkdf-sha256-aes256gcm", "pub": "<b64url, 32 bytes>", "kid": "<b64url>"}
```

- `kid` = b64url de los 8 primeros bytes de `sha256(pub)`.
- Puede cambiar en cada `hello` (al reconectar): nido la guarda **por conexión**, nunca en el
  grupo.
- nido comprueba `alg`, que `pub` sean 32 bytes y que `kid` cuadre. Si algo falla (o no viene),
  el navegador funciona igual, pero `fill_secret` contesta `this browser's extension does not
  support secrets (update nido-chrome)`.

### El sobre

- **base64url sin relleno** en todos los campos binarios.
- Todo texto en UTF-8.

1. nido genera una clave efímera X25519, `eph`, y su pública `epk`.
2. `shared` = X25519(eph, pub).
3. `key` = HKDF-SHA256(ikm=`shared`, salt=`epk‖pub` (los 64 bytes, tal cual),
   info=`"nido-secret-v1"`, L=32).
4. AES-256-GCM con `key`, `nonce` aleatorio de 12 bytes y
   AAD = `"nido-secret-v1|" + browser_id + "|" + id` (`id`, el del `tool_call` de
   `fill_secret`, en decimal). `browser_id` es el id que nido asigna al navegador y le manda
   en el `welcome`, no el que la extensión se pone a sí misma en el `hello`.
5. `ct` = el cifrado seguido de la etiqueta de 16 bytes (lo que dan WebCrypto y el crate
   `aes-gcm`).

El texto en claro es este JSON:

```
{"v":1,"name":"github","value":"…","origins":["https://login.example.com"],"fields":["password"]}
```

- `origins` y `fields` llevan **solo el par aprobado para este campo**: un origen y un tipo. Así
  no se cruzan aprobaciones (con (a, password) y (b, username), dos listas permitirían
  (b, password)).
- La extensión, antes de escribir, comprueba que el campo sigue siendo de un origen de
  `origins` y de un tipo de `fields` (pudo navegar entre los dos pasos).

### Paso interno 2: `fill_secret`

```
{type:"tool_call", id, session, session_name, tool:"fill_secret",
 input:{tabId, ref | coordinate, secret:"github", sealed:{kid, epk, nonce, ct}}}
```

- La extensión contesta un `tool_result` normal. Su texto, si no es error, no llega a la sesión:
  nido contesta su propio texto.
- Si es error, el texto de la extensión **no** llega a la sesión. Debe empezar por uno de estos
  códigos (seguido o no de `:` y un detalle, que nido no pasa):

  | Código | Qué pasó |
  |---|---|
  | `secret_key_stale` | La clave no es la de ahora (`kid` distinto). |
  | `tab_tainted` | En la pestaña se usó `javascript_tool` desde la última carga. |
  | `target_changed` | El campo ya no es de un origen de `origins` o de un tipo de `fields`. |
  | `field_not_found` | No hay campo en ese `ref` o esa coordenada. |
  | `field_not_editable` | El campo no se puede editar. |
  | `tab_not_found` | La pestaña no existe o no es de la sesión. |
  | `bad_envelope` | El sobre no se abre (AAD, etiqueta, JSON). |
  | `replayed_id` | Ese `id` de `tool_call` ya se usó. |

  nido contesta a la sesión `the browser did not write the secret (<código>)`. Cualquier otro
  texto: `the browser reported an error`.
- Con `secret_key_stale`, la clave cambió: nido pide la de ahora, vuelve a sellar (sobre nuevo,
  `id` nuevo) y reintenta **una vez**.
- `top_origin` no va en el sobre (el vector no cambia): lo comprueba nido al aprobar, con lo que
  dijo `secret_target`. Si la pestaña cambia de documento entre los dos pasos, el campo ya no
  está (`field_not_found`) o es de otro origen (`target_changed`).

### El `id` del `tool_call`

El AAD lleva el `id`, así que nido lo elige **antes de sellar**:

- Para `fill_secret`, el `id` es un número al azar entre 2^52 y 2^53 − 1. Así:
  - no choca con los del contador normal (que empieza en 1);
  - JavaScript lo representa exacto.
- Si el navegador es de otro equipo, el `id` lo elige el equipo de la sesión y va en el
  `browser_call` (`call_id`). El equipo del navegador lo usa tal cual, o falla si ya hay una
  llamada en curso con ese id.
- Para la extensión no cambia nada: ve un `tool_call` con su `id` de siempre.

### Vector de prueba

Valores sintéticos. Coinciden la WebCrypto de Node 24 y `cryptography` de Python, y los
comprueba una prueba de nido:

| | |
|---|---|
| clave privada del navegador (`d` de un JWK X25519) | `2nHgE7k5OwopvdmHLaSc1Vw5wcx-s15KOURuYVapzbU` |
| `pub` | `VouwXzZ6pdm1qU3YbsqFH9msP-I0FAfEOmEnfRsX4BM` |
| `kid` | `agk-v4h1Z1s` |
| clave privada efímera | `gOImwJHHPNNeMDawCY1AOmgW6pjsgBh-fidLFY70rBI` |
| `epk` | `oCsus-v8LtjEE_PBbjJzjFn5yG2BxO7Txd5N4N2iCHM` |
| `shared` | `KB7IZaI-vefc71wzX_kU5EObYGs-YArLtFvfOmL0vlI` |
| `key` (HKDF) | `hlmmNMdq89VT2Sv8fF7Y-UjpDwti7zqIaeTht706hrE` |
| `nonce` | `pdVyK1-hqlmtKY33` |
| `browser_id` | `k3j9x2qa` |
| `id` | `4503599627370497` |
| AAD | `nido-secret-v1|k3j9x2qa|4503599627370497` |

Texto en claro (bytes exactos):

```
{"v":1,"name":"example-login","value":"correct horse battery staple","origins":["https://login.example.com"],"fields":["password"]}
```

`ct`:

```
5kABz_iVNOTFAegQU4i85OSys8alwB7LrnVbIrD0B6IRGG0ApbnE-6JJRf4DhJCqTQceHG5kImILyJigkZ7N3amGw9BrjQFGGFpZatRp_LleEw_6JrDQuBGrmv7ZzuHvdAWRC0Q3p-MMI4v6a52WNmrvgUAFUrWdE54GPdD2FlAOHxkRw3QJ89iL0n7DIeNARzv6
```

Para abrirlo con WebCrypto (como la extensión):

1. `importKey("jwk", {kty:"OKP", crv:"X25519", d, x: pub}, {name:"X25519"}, false, ["deriveBits"])`.
2. `deriveBits({name:"X25519", public: <epk importada "raw">}, …, 256)`.
3. `importKey("raw", shared, "HKDF", …)`.
4. `deriveKey({name:"HKDF", hash:"SHA-256", salt: epk‖pub, info:"nido-secret-v1"}, …, {name:"AES-GCM", length:256})`.
5. `decrypt({name:"AES-GCM", iv: nonce, additionalData: AAD}, key, ct)`.

## 5. Entre equipos

La sesión está en A y el navegador en B:

1. A manda `secret_target` a B por `browser_call` (como cualquier herramienta).
2. A pregunta al usuario (su almacén, su `SessionView`).
3. A pide a B la clave de la conexión del navegador con un método `MODE_PEER` nuevo:

   ```
   browser_secret_key {browser_id} → {alg, pub, kid, paired_at, identity}
   ```

   - `paired_at` (ms): cuándo se emparejó ese navegador en B; va a `browser.paired_at` de la
     vista.
   - `identity`: la huella de su clave estática (ver «Almacén»); va a la aprobación junto con la
     clave de B como `machine`. Si no viene, A no sella (`NO_SUPPORT`).

   Contesta 409 si el navegador no está conectado o no tiene clave.
4. A sella con esa clave y el `id` que elige, y manda `fill_secret` por `browser_call` con
   `call_id`.
5. B lo pasa a la extensión con ese `id`. B nunca ve el valor.

Compatibilidad: es un método nuevo de `MODE_PEER` y un parámetro nuevo (`call_id`) de
`browser_call`. El canal no cambia. Un B con nido 0.14.0 no conoce `browser_secret_key`: A
contesta `the browser's machine runs a nido without browser secrets (update it)` y no sella
nada.

## 6. El valor en claro

- Nunca va a registros, errores, la `SessionView`, la transcripción ni la respuesta a la sesión.
- Fuera del disco, vive solo:
  - en la respuesta del dispositivo, mientras se guarda;
  - al sellar: se lee del fichero, se sella y se suelta.
- Se borra de memoria al soltarlo (`zeroize`) donde es razonable: el valor leído, el JSON en
  claro y la clave derivada. El cuerpo HTTP de la respuesta del dispositivo no se puede borrar.
- Los tipos que lo llevan no implementan `Debug`.
- Los errores de serde de lo que lleva el valor no se enseñan (podrían citarlo).
- En Linux, `nido serve` se marca no volcable (`prctl(PR_SET_DUMPABLE, 0)`): sin volcados de
  memoria y sin `ptrace` ni `/proc/<pid>/mem` desde otros procesos del mismo usuario que no sean
  root. Lo que lanza (los `exec`) vuelve a ser volcable. En macOS no se hace nada.

## 7. Modelo de amenazas

**Lo que protege.** Claude no ve el valor por sus herramientas ni por la conversación, al mismo
nivel que los secretos de `secret`: ni en la respuesta de `fill_secret`, ni en errores, ni en
lo que devuelven las herramientas del navegador después de escribirlo. Protege del descuido
(una sesión que lee una página, copia un error o hace una captura), no de una sesión que ataca.

**Lo que no protege.** Una sesión que ejecuta programas a propósito puede saltárselo hasta que
haya aislamiento a nivel de sistema (otro usuario o un sandbox: es otro proyecto). Caminos
conocidos:

- **Leer el disco**: el almacén, `phones.json` o `browsers.json` con un python cualquiera
  (mismo usuario). Las reglas de permisos de Claude lo frenan; el sistema, no.
- **Dispositivos falsos**: emparejar un teléfono o una web de mentira (la sesión tiene el token
  principal) y aprobarse a sí misma. Lo frenan, sin cerrarlo: el aviso `Dispositivo emparejado`
  y que un dispositivo de menos de 1 hora, o emparejado después de la pregunta, no puede
  aprobar.
- **Dispositivo falso preparado de antes**: la sesión lo empareja, espera una hora y luego
  pregunta y se aprueba. Para esto la regla de la hora no sirve: **la única señal es el aviso**
  `Dispositivo emparejado` (de su equipo y de los demás, y guardado hasta que pueda salir).
- **Navegador falso**: emparejar una extensión de mentira. Lo frenan: la aprobación es por
  navegador e identidad (una nueva siempre pregunta), el aviso `Navegador emparejado`, el
  destacado de «emparejado hace menos de 24 h» y el de «primera vez».
- **Equipo falso**: un «equipo B» con su propio nido que entra en el grupo y dice tener el
  navegador. Lo frenan: el aviso `Equipo nuevo en el grupo` (de cada equipo) y que un id de
  navegador no puede cambiar de equipo.
- **Un equipo B de verdad que miente**: el equipo de la sesión se cree lo que B dice de sus
  navegadores (su clave, su `identity` y su `paired_at`). Un B comprometido puede mentir y
  recibir sobres para una clave suya. Riesgo aceptado: un equipo del grupo ya es de confianza
  (tiene el llavero del tablero y sus dispositivos entran en todos).

**Qué avisa y dónde** (ver «Avisos de dispositivos y equipos nuevos»): un navegador, solo en su
equipo; un teléfono o una web, en el equipo en el que se empareja y en cada uno de los demás al
enterarse; un equipo nuevo, en cada equipo al enterarse; y el que se une, una vez. Los avisos
que no pueden salir se guardan (20, 7 días).

**Lo que tiene que cumplir la extensión** (lo cumple nido-chrome ≥ 0.2.0: sus pruebas
`e2e-secrets`):

- No escribe en una pestaña en la que se usó `javascript_tool` desde la última carga
  (`tab_tainted`).
- Después de escribir, y hasta que la pestaña cambie de documento:
  - `javascript_tool` está bloqueado en esa pestaña;
  - el campo queda marcado (`data-nido-secret`);
  - `read_page`, `find`, `get_page_text` y `form_input` no dan su valor;
  - no se puede escribir en él;
  - `-webkit-text-security` lo saca de las capturas;
  - el valor se enmascara en todo lo que devuelven las herramientas.
- Todo eso aguanta un reinicio del service worker.
- **Rechaza un `id` de `tool_call` de `fill_secret` repetido** (`replayed_id`): un sobre
  capturado no se puede volver a usar.

## Pruebas

- **Unidad:**
  - el vector de arriba;
  - nombres válidos;
  - comprobación de `secret_key`;
  - comprobación de `secret_target` (kind null, origen, url);
  - almacén (aprobar, olvidar un origen, borrar; nunca devuelve el valor por la API; cada uno
    de los seis campos de la aprobación cuenta);
  - la respuesta del dispositivo (token, value sí/no, dispositivo demasiado nuevo, 409);
  - `merge` no deja cambiar de equipo a un navegador;
  - códigos de error de la extensión.
- **Integración**, con la extensión de mentira de `tests/browser.rs`, que abre el sobre con su
  clave privada:
  - escritura bien hecha (pide valor y aprobación; la segunda vez, sin preguntar);
  - rechazo del usuario;
  - `kind` null sin preguntar;
  - clave cambiada (`secret_key_stale`) con un reintento;
  - llamada entre equipos;
  - la sesión no puede llamar a `secret_target` ni mandar `sealed`;
  - otro `top_origin` vuelve a preguntar; `first`; un dispositivo demasiado nuevo; 409;
  - errores de la extensión: solo pasa un código conocido;
  - entre equipos, la aprobación queda ligada al equipo y a la identidad que da el otro.
- Otro equipo u otra identidad vuelven a preguntar: en la prueba del almacén.
- Los avisos: en `e2e.rs` (que se avisa al emparejar un teléfono), en `group.rs` (lo que llega
  del grupo, una vez; nada al unirse ni al arrancar), en `server.rs` (los textos y que esperan
  en el disco sin hub) y en `notices.rs` (tope y caducidad).
