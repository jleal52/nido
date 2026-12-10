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
  «manchada», el campo no se puede editar… nido se los pasa a la sesión tal cual.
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

- En `<state>/secrets/navegador/`, dentro de la carpeta protegida de secretos (0700; ningún
  Claude que lance nido la puede leer ni tocar). Ni `secret` ni `nido secrets` la ven: sus nombres
  van a `equipo/` y `sesiones/`.
- Un fichero por secreto, `<nombre>.json` (0600, escrito entero o nada):

  ```
  {"name": "github", "value": "…", "at": 1765400000000,
   "approvals": [{"browser": "k3j9x2qa", "origin": "https://login.example.com",
                  "kind": "password", "at": 1765400000000}]}
  ```

- Una aprobación es **(navegador, origen, tipo)**: el id de nido del navegador, el origen del
  documento del campo y el tipo de campo.
  - Un navegador nuevo, o el mismo reemparejado (con otro id), siempre pregunta.
  - Si no fuera por navegador, una sesión (que tiene el token principal y puede hacer
    `nido browser pair`) podría emparejar una extensión falsa con su propia clave, decir un
    origen ya aprobado y recibir el valor sellado para ella, sin que nadie preguntara.
- No caduca: sale con `nido browser secrets rm` o `forget`. Las de un navegador quitado
  (`nido browser rm`) quedan sin efecto: su id no vuelve.

### Cuándo se pregunta

Con el `secret_target` ya comprobado:

| Situación | Qué pasa |
|---|---|
| El secreto existe y (navegador, origin, kind) está aprobado | Sin preguntar: se sella y se escribe. |
| El secreto existe y eso no está aprobado | Se pide **solo la aprobación**. |
| El secreto no existe | Se pide **el valor y la aprobación**. |
| El usuario rechaza | Error: `the user did not approve «github» for https://login.example.com`. |
| Nadie contesta en 15 min | Error: `nobody answered in 15 minutes`. |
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
  "session": {"id": "aaaa1111", "name": "deploy", "machine": "wsl"},
  "since": 1765400000000,
  "until": 1765400900000             // since + 15 min
}
```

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
- Respuestas:
  - 200 `{"ok": true}`.
  - 400: petición no válida; falta el valor (si `new`); sobra el valor (si no `new`); valor vacío
    o de más de 16 KB.
  - 403: no es un dispositivo.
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

### Aviso al emparejar un navegador

Cada vez que se empareja un navegador (`nido browser pair` termina bien), nido manda un aviso
al teléfono del usuario (normal, no urgente):

- Título: `Navegador emparejado`.
- Texto: `<nombre> en <equipo>`.

Así, una extensión falsa que empareje una sesión no pasa desapercibida.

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
   `fill_secret`, en decimal).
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
- Si es error, el texto se pasa a la sesión, salvo que contuviera el valor (nido lo cambia por
  `the browser reported an error`).
- Si el error empieza por `secret_key_stale`, la clave cambió: nido pide la de ahora, vuelve a
  sellar (sobre nuevo, `id` nuevo) y reintenta **una vez**.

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
   browser_secret_key {browser_id} → {alg, pub, kid, paired_at}
   ```

   `paired_at` (ms) es cuándo se emparejó ese navegador en B: va a `browser.paired_at` de la
   vista.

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

## Pruebas

- **Unidad:**
  - el vector de arriba;
  - nombres válidos;
  - comprobación de `secret_key`;
  - comprobación de `secret_target` (kind null, origen, url);
  - almacén (aprobar, olvidar un origen, borrar; nunca devuelve el valor por la API);
  - la respuesta del dispositivo (token, value sí/no).
- **Integración**, con la extensión de mentira de `tests/browser.rs`, que abre el sobre con su
  clave privada:
  - escritura bien hecha (pide valor y aprobación; la segunda vez, sin preguntar);
  - rechazo del usuario;
  - `kind` null sin preguntar;
  - clave cambiada (`secret_key_stale`) con un reintento;
  - llamada entre equipos;
  - la sesión no puede llamar a `secret_target` ni mandar `sealed`.
