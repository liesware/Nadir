# Mapa de capacidades

Qué puede probar Nadir, de un vistazo: por protocolo, por mutador y por modo. Cada fila enlaza a la página que lo explica en detalle. Cuando se agrega un mutador o un modo, esta página se actualiza en el mismo cambio.

## 1. Protocolos

| Protocolo | Qué prueba | Mutadores | Reglas implícitas | Qué se observa |
|---|---|---|---|---|
| [`http`](cases.md) | Una API HTTP descrita en OpenAPI, como un flujo de varios pasos | `json`, `http` (alias `headers`), `body`, `file`, `file_fuzz`, renombrar claves, `examples` | `schema:rejects-invalid`, `example:<id>`, `fuzz:key:<clave>`, `body:handled`, `http:refuses`, `http:expect` | `response.status`, `response.header.*`, `response.body.*` |
| [`http_raw`](http-raw.md) | El mensaje HTTP en sí: bytes mal formados que el cliente normal no envía | `malform` | `wire:handled` | El status, o que cerró la conexión |
| [`cli`](cli.md) | Un comando local, o un servicio que arranca y se sondea (`service`) | `envar`, `envfile`, `json` y `body` (con `file`) | `startup:refuses`, `startup:defaults`, `envfile:refuses`, `file:handled`, `file:refuses`, `file:expect` | `process.exit_code`, `stdout`, `stderr`, `timed_out`, `ready`, `stopped_code` |
| [`file`](file.md) | Archivos que el target vuelve a leer mientras corre (recargas): los reemplaza en su `workdir` en medio del caso | `json` y `body` (con `file`), sin `expect` | — | Nada; el efecto lo juzgan los pasos siguientes |

Común a todos: [`print` y `debug`](output.md), [`hidden`](experiment.md#hidden-qué-se-oculta), [oráculos](oracles.md), crashes al momento en `artifacts/crashes/` y [`replay`](output.md#resultados-y-reproducción).

## 2. Mutadores por protocolo

**Límite de rutas aleatorias:** en `protocol: http`, los valores aleatorios de parámetros de ruta se recortan a [`protocols.http.max_path_chars`](experiment.md#estructura-completa) caracteres (4096 por defecto), para que la URL quepa en el cliente. `http_raw` no tiene ese límite.

**Tipo de caso:** *enumerado* significa un caso fijo por valor, que corre siempre y cuenta contra `max_cases`. *Aleatorio* significa que solo corre con `strategy: fuzz`, cuenta contra `max_execs` y se repite desde la semilla.

**Orden de la enumeración.** Caso base → variantes de `json` y `http` → `examples` → `file` / `file_fuzz` → `envfile` → `malform` → `body` → `envar`. Si se agota `max_cases`, los casos al final de la secuencia quedan fuera. Con `strategy: fuzz`, puede seguir la fase aleatoria y el motivo de parada final puede cambiar. El progreso y el resumen indican por separado el recorte de la enumeración.

### `protocol: http`

| Mutador | Qué cambia | Opciones | Tipo de caso | Lo juzga |
|---|---|---|---|---|
| [`json`](cases.md#mutators-catálogos-de-valores) | Valores de campos del cuerpo JSON, también dentro de listas (`items.1.x`, `items.*.x`) | `fields`, `mode`, `values`, `length` (un campo) o `flips`, `path`, `expect`; también sobre un campo con `bind` a la salida de otro paso | Enumerado (catálogos, `values`, `path`, recorrido de `flips` con `each`) y aleatorio (generadores; con `fuzz`, todos sus campos salvo las listas exactas) | Tus oráculos; con `mode: schema`, también `schema:rejects-invalid`; con `expect`, `http:refuses` o `http:expect` en lugar de tus oráculos, solo en los casos de ese mutador |
| [`http`](cases.md#http-cabeceras-y-parámetros-de-ruta) | Cabeceras (`header.X`, también `Content-Type`), parámetros de ruta (`path.x`) y el método (`method`, con `mode: methods`); reemplaza el `bind` | `fields`, `mode`, `values`, `length` (un campo) o `flips`, `path`, `expect` | Igual que `json` | Igual que `json` |
| `headers` | Alias anterior de `http` para cabeceras | `fields`, `values` | Enumerado | Tus oráculos |
| [`body`](cases.md#use-body-caracteres-aleatorios-en-el-cuerpo-json) | El texto del cuerpo JSON ya serializado: inserta, borra, reemplaza o duplica caracteres | `mode` (los alfabetos de los generadores), `edits: {max}` o `flips`, `byte_sizes`, `expect` | Aleatorio; enumerado con `flips` y `each`, y con `byte_sizes` | `body:handled`; con `expect`, también `http:refuses` o `http:expect` |
| [`file`](cases.md#corpus-de-texto-por-líneas) | Un campo del cuerpo, desde las líneas de un archivo, en ciclo hasta `repetitions` (solo letras, dígitos y espacios) | `fields` (uno), `path`, `repetitions` | Enumerado | Tus oráculos |
| [`file_fuzz`](cases.md#corpus-de-texto-por-líneas) | Lo mismo, usando cada línea como semilla de un generador | `fields` (uno), `path`, `repetitions`, `mode`, `seed`, `length` | Enumerado, con semilla fija | Tus oráculos |
| [Renombrar claves](cases.md#nombres-de-claves-y-sintaxis-json) | Nombres de propiedades del cuerpo (`use: json` con `keys`) | `keys`, `mode` (`alpha`, `alphanum`, `num`, `raw`), o `rename_to` con `expect_status` | Aleatorio (`mode`) o enumerado (`rename_to`) | Tus oráculos; con `expect_status`, también `fuzz:key:<clave>` o `example:<id>` |
| [`examples`](cases.md#examples-casos-concretos-con-status-esperado) | Un valor concreto en un campo, o un JSON roto (`syntax`) | `field` y `value`, o `syntax`; `expect_status` | Enumerado | `example:<id>` (el status exacto) |

Para arrancar el servicio: [`target`](experiment.md#target-que-nadir-arranque-tu-servicio), con [`workdir.copy` y `restart: each_case`](experiment.md#estado-aislado-workdir-y-restart) para que cada corrida o cada caso empiece desde los mismos archivos.

### `protocol: http_raw`

| Mutador | Qué cambia | Opciones | Tipo de caso | Lo juzga |
|---|---|---|---|---|
| [`malform`](http-raw.md) | El mensaje HTTP: método, versión, ruta, cabeceras, `Content-Length`, *chunked*, terminación | `mode: catalog`, `only`, `sizes` (`uri`, `header`, `headers`) | Enumerado (28 malformaciones) | `wire:handled` |

Catálogo de `malform`: `bad_method`, `lowercase_method`, `bad_version`, `missing_version`, `double_space`, `huge_uri`, `nul_in_path`, `cr_in_path`, `crlf_injection`, `bare_lf`, `header_without_colon`, `space_before_colon`, `folded_header`, `many_headers`, `huge_header`, `missing_host`, `duplicate_host`, `short_length`, `long_length`, `negative_length`, `non_numeric_length`, `conflicting_lengths`, `length_and_chunked`, `bad_chunk_size`, `unterminated_chunked`, `trailing_bytes`, `no_header_terminator`, `truncated_request`.

### `protocol: cli`

| Mutador | Qué cambia | Opciones | Tipo de caso | Lo juzga |
|---|---|---|---|---|
| [`envar`](cli.md#use-envar-variar-variables-de-entorno) | Una variable de entorno por caso (o la quita) | `variables` (lista, mapa, `all` o `spec`), `mode`, `values`/`value`, `path`, `length` o `flips` | Enumerado (catálogos, `values`, `path`, `absent`, recorrido de `flips` con `each`) y aleatorio (generadores) | Tus oráculos |
| [`envar`, `mode: spec`](cli.md#mode-spec-valores-que-violan-la-especificación) | Cada variable de un archivo de especificación, con los valores que la documentación prohíbe | `spec`, `only`; en la especificación: tipo, `used_when`, `skip`, `required`, `max_mode`, `max_size` | Enumerado | `startup:refuses`; el caso `unset`, `startup:refuses` o `startup:defaults` |
| [`envfile`](cli.md#use-envfile-romper-el-archivo-env) | El archivo `.env` que copia `workdir`, roto de una forma por caso | `file`, `limits`, `prohibited`, `only` | Enumerado (14 casos, más `prohibited` y `limits`) | `envfile:refuses` |
| [`json` con `file`](cli.md#use-json-y-use-body-con-file-mutar-un-archivo-json) | Un campo por caso de un archivo JSON que copia `workdir` | `file`, `fields` (con índices: `routes.0.path`), `mode`, `values`, `path`, `length` o `flips`, `expect` | Enumerado (catálogos, `schema` con el tipo de cada valor, `values`, `path`, recorrido de `flips` con `each`) y aleatorio (generadores) | Tus oráculos y `file:handled`; con `expect`, `file:refuses` o `file:expect` |
| [`body` con `file`](cli.md#use-json-y-use-body-con-file-mutar-un-archivo-json) | El texto de un archivo que copia `workdir` | `file`, `mode`, `edits.max` o `flips`, `byte_sizes`, `expect` | Aleatorio con `strategy: fuzz`. Enumerado por tamaño o con `flips` y `each` | `file:handled`, más `file:refuses` o `file:expect` cuando corresponde |

Para arrancar el programa en cada caso: [`env_file`, `workdir` y `service`](cli.md#env_file-workdir-y-service-arrancar-un-servicio-en-cada-caso).

## 3. Modos por mutador

La regla es que todo modo funcione en todo mutador. Si un transporte no puede llevar ciertos caracteres, el modo se mantiene y esos caracteres se filtran. La columna `json` vale también para `json` con `file` en pasos `cli`.

| Modo | `json` | `http` | `envar` | Notas |
|---|---|---|---|---|
| `edge_cases` | ✓ | ✓ | ✓ | `""`, `"a"×200`, `"A"×200`, `"测试"`, `"RESERVED"` |
| `unconstrained` | ✓ | ✓ (cabeceras sin `nul_byte`) | ✓ (sin `nul_byte`; más `non_unicode`) | Incluye `</script>`, `' OR '1'='1`, `${}`, 65 536 caracteres |
| `alpha` / `alphanum` / `num` / `raw` / `hex` / `base64url` | ✓ | ✓ (`raw` sin controles en cabeceras) | ✓ (`raw` sin NUL) | Aleatorios; con `length: {reference, max}` o con `flips` |
| `flips` (con uno de los anteriores) | ✓ (campos de texto) | ✓ (con un valor literal) | ✓ (con un valor literal) | Reemplaza N caracteres del valor original (`flips: N`), entre `min` y `max` (`{min, max}`), o en un recorrido enumerado de `min` a `max` con `each` casos por cantidad; también en `body`, sobre el texto completo |
| `values` | ✓ (después del catálogo; `mode: values`: solo la lista) | ✓ (`mode: values`: solo la lista) | ✓ | Enumerados; una lista sola (`mode: values` o `path`) no entra en la fase aleatoria |
| `path` | ✓ | ✓ (cabeceras sin líneas con controles) | ✓ | Un caso por línea; replay se niega si el archivo cambió |
| `absent` | — | ✓ (sin la cabecera o con el segmento vacío) | ✓ (sin la variable) | En `json`, quitar una clave lo cubre renombrar claves |
| Catálogo desde un documento | `schema` (OpenAPI; en un archivo de `cli`, el tipo de cada valor) | `schema` (OpenAPI) | `spec` (archivo de especificación) | Valores fuera del esquema documentado |

**Sin equivalente en los demás, a propósito:**
- `malform`, `envfile` y `body` rompen el mensaje, el archivo o el texto del cuerpo completo, no un valor (`body` usa los alfabetos de los generadores);
- `non_unicode` solo existe en `envar`, porque JSON y las cabeceras no pueden llevar bytes que no son UTF-8.

## 4. Reglas implícitas

Se agregan solas a los casos de su tipo. Las tres primeras se suman a tus oráculos, igual que `file:handled` en los casos de `json` con `file`. Con `body:handled`, `wire:handled`, `startup:refuses`, `startup:defaults`, `envfile:refuses` y `file:handled` en los casos de `body` con `file`, en cambio, tus oráculos del paso solo juzgan el caso base: describen el programa bien configurado, no el roto. Lo mismo pasa con `file:refuses`, `file:expect`, `http:refuses` y `http:expect`, en los casos del mutador que declara `expect`.

| Regla | Casos que juzga | Exige | Falla con |
|---|---|---|---|
| `schema:rejects-invalid` | `mode: schema` (salvo `at_max_length`) | Un status ≥ 400 | Status 2xx o 3xx |
| `example:<id>` | Cada ejemplo, y los renombres fijos (`rename_to`) | El `expect_status` exacto | Otro status |
| `fuzz:key:<clave>` | Los renombres generados (`keys` con `mode`) que llevan `expect_status` | El `expect_status` exacto | Otro status |
| `body:handled` | `body` | Una respuesta sin 5xx antes del timeout (cerrar la conexión falla) | `ServerError`, `Unresponsive` |
| `wire:handled` | `malform` | Una respuesta sin 5xx, o la conexión cerrada, antes del timeout | `ServerError`, `Unresponsive` |
| `startup:refuses` | `mode: spec` (y `unset` con `required: true`) | Salir con código distinto de 0 antes de `ready`, nombrando la variable y sin mostrar el valor | `AcceptedInvalidConfig`, `Crash`, `Unresponsive`, `Security`, `Assertion` |
| `startup:defaults` | El `unset` de una variable opcional de `mode: spec` | Arrancar con el valor por defecto (`ready`, o salir con 0) | `Assertion`, `Crash`, `Unresponsive` |
| `envfile:refuses` | `envfile` | Negarse a arrancar, decir la línea (o el archivo) y no mostrar el valor | `AcceptedInvalidConfig`, `Crash`, `Unresponsive`, `Security`, `Assertion` |
| `file:handled` | `json` y `body` con `file` (`cli`) | Terminar limpio, aceptando o rechazando el archivo: sin *panic* (101), señal ni cuelgue | `Crash`, `Unresponsive` |
| `file:refuses` | Los casos de un mutador con `expect: refuses` | Negarse: no quedar listo y salir con un código distinto de 0, sin *panic*, señal ni cuelgue | `AcceptedInvalidConfig`, `Crash`, `Unresponsive` |
| `file:expect` | Los casos de un mutador con `expect: {select, …}` | La aserción del mutador (con `when` opcional) | `Assertion`, o `Security` con `kind: security` |
| `http:refuses` | Los casos de un mutador `json`, `http` o `body` con `expect: refuses` en un paso `http` | Un 4xx antes del timeout | `ServerError` (5xx), `Assertion` (otro status), `Unresponsive` |
| `http:expect` | Los casos de un mutador `json`, `http` o `body` con `expect: {select, …}` en un paso `http` | La aserción del mutador sobre la respuesta (con `when` opcional) | `Assertion`, o `Security` con `kind: security` |

## 5. Oráculos y selectores

| Oráculo | Comprueba | Protocolos |
|---|---|---|
| [`openapi`](oracles.md) | Status no 5xx y documentado en el OpenAPI | `http` |
| [`openapi_schema`](oracles.md) | El cuerpo cumple el JSON Schema de la respuesta | `http` |
| [`record_absent`](oracles.md) | Que un recurso no exista | `http` |
| [`assert`](oracles.md) | `equals`, `one_of`, `not_equals`, `matches` (regex), `length_equals`, `contains`, `each` (cada elemento de una lista, [emparejado por posición](oracles.md#listas--y-each)), `count` (cuántos cumplen), `exists` o `absent` sobre un selector, con `when` opcional; todos menos `matches`, `exists` y `absent` aceptan la salida de un paso anterior o del mismo ([comparar con otro paso](oracles.md#comparar-con-otro-paso)); con `kind: security`, un fallo es `Security` | Todos |

| Selector | Protocolos |
|---|---|
| `response.status`, `response.header.<Nombre>`, `response.body.<ruta>` (con `[n]` o `[*]`), `response.text` | `http`, `http_raw` |
| `steps.<id>.response.<…>` (un paso anterior) | `http` |
| `request.body.<ruta>`, `request.path.<nombre>` (lo enviado; solo en `outputs.from`) | `http` |
| `responses[*].<…>` (cada copia de un paso [`concurrent`](experiment.md#concurrent-enviar-a-la-vez)) | `http` |
| `process.exit_code`, `process.stdout`, `process.stdout_json.<ruta>`, `process.stderr`, `process.timed_out` | `cli` |
| `process.ready`, `process.stopped_code` | `cli` con `service` |

## 6. Registros y `replay`

Cada caso guardado se repite con `nadir replay`. El tipo de caso decide la versión del registro y desde dónde se reconstruye:

| Versión | Tipo de caso | Se reconstruye desde |
|---|---|---|
| 1 | Registros antiguos | Su posición en el catálogo |
| 2 | Caso base, variante de un mutador (también `json` con `file`), ejemplo con `field`/`value`, caso aleatorio histórico | El nombre del valor en el catálogo, el ejemplo, o la semilla y la iteración |
| 3 | `file` / `file_fuzz` | La línea, la iteración y la huella del archivo |
| 4 | Ejemplo que cambia el JSON entero (`syntax`, renombre fijo) | El ejemplo guardado |
| 5 | `malform` | El nombre de la malformación |
| 6 | `envar` | La variable y el caso (`value`, `line`, `spec`, `catalog`, `unset`) |
| 7 | `envfile` histórico | El nombre del caso |
| 8 | `envfile` | El nombre del caso, el archivo copiado y su huella |
| 9 | Caso enumerado de `body` histórico | El tamaño o el número y la repetición del cambio |
| 10 | Caso enumerado de `body` o caso aleatorio | El identificador del caso o la semilla y la iteración, con huellas de las fuentes |
| 11 | Caso con `target.workdir` | La versión del tipo de caso y las huellas de los archivos de estado inicial del target |

`replay` se niega si el YAML del experimento cambió o si cambió el archivo de un caso de `path`, `file` o `file_fuzz`, o el archivo de origen de una variante de `json` con `file`. Un caso aleatorio o un caso `body` HTTP de versión 10 también requiere el OpenAPI original. Las variantes individuales pueden usar un OpenAPI actualizado si el campo y el valor guardado siguen siendo compatibles.

Si cambia o falta una fuente registrada en la versión 10, `replay` devuelve código `2` antes del arranque. Los casos históricos de `body` y los aleatorios sin huellas se pueden reproducir con un aviso de fuentes sin verificar. [Formato de las huellas](output.md).

## 7. Diagnósticos fuera de los oráculos

No todo lo que sale mal es un hallazgo de una regla. Esto es lo que Nadir registra aparte:

| Resultado | Qué significa | Dónde queda |
|---|---|---|
| Hallazgo (regla que falla) | Un oráculo o una regla implícita falló | `artifacts/crashes/`, se repite con `replay` |
| `process_exit` | El servicio que arrancó `target` terminó durante la ejecución | `artifacts/crashes/` |
| `transport_error`: `connection_failed`, `timeout`, `reset`, `connection_closed`, `body_read_failed` | La petición salió y la conexión falló | `artifacts/transport-errors/`, una captura por paso, motivo y fase |
| `transport_error (unsendable)` | El cliente HTTP no pudo armar la petición (URL de más de 65 534 bytes, cabecera inválida): no llegó nada al servicio | Solo en el caso; los oráculos del paso quedan `inconclusive` |
| `transport_error (tls_failed)` | El servidor HTTPS presentó un certificado que Nadir no acepta (autofirmado sin `tls_skip_verify: true`, nombre que no coincide) o el handshake falló | `artifacts/transport-errors/`, una captura por paso, motivo y fase |
| `invalid_url`, `destination_rejected` | La configuración apunta a una URL inválida, o fuera de loopback sin `protocols.http.remote: true` (los registros viejos dicen `non_loopback`) | Error de preparación |
| Enumeración cortada por `max_cases` | Quedaron casos enumerados sin correr (los últimos del orden: `malform`, `body`, `envar`) | Solo en la salida: el progreso (`Enumeration cases: 40/185 · max_cases runs 99`) y el resumen (`99 of 185 (max_cases reached: …)`); no cambia el código de salida |

En los casos que juzgan `wire:handled` y `body:handled`, un timeout o un cierre de conexión es parte de la regla (falla o pasa según cada una), no un error de transporte. Detalles en [`output.md`](output.md#diagnósticos-fuera-de-los-oráculos).
