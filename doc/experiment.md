# Configuración: el archivo de experimento

## Estructura completa

Este bloque es un mapa de todas las opciones, no un experimento para copiar: los `{}` marcan bloques que se explican más abajo. Para uno que funciona, empieza por la [guía](guide.md).

```yaml
version: 1                       # obligatorio, solo existe la versión 1

experiment:
  name: mi-experimento           # nombre libre
  max_cases: 12                  # casos totales, incluido el caso base (1–1000)
  hidden: [API_KEY]              # opcional: variables cuyo valor sale como [hidden]
  exploration:
    strategy: enumerate          # opcional; "enumerate" (por defecto) o "fuzz", ver más abajo
    # max_fields: 2              # solo con fuzz: como mucho N partes por caso aleatorio

  target:                        # opcional: Nadir arranca y para tu servicio
    command: ["./mi-servidor", "--port", "${target.port}"]
    ready:
      path: /health

  protocols:
    http:
      base_url: http://127.0.0.1:8080   # sin remote, solo IPs loopback
      # remote: true                    # opcional: permite cualquier host (nombre o IP)
      # tls_skip_verify: true           # opcional, con https: no verifica el certificado
      openapi: ./openapi.yaml           # ruta relativa al YAML del experimento
      timeout_ms: 2000                  # opcional, por defecto 2000
      max_path_chars: 4096              # opcional: largo máximo de un parámetro de ruta aleatorio
    cli:
      timeout_ms: 5000                  # opcional, por defecto 5000

  steps:                        # se requiere al menos un paso; se ejecutan en orden
    - id: login                  # identificador único del paso
      protocol: http             # http, http_raw (peticiones mal formadas), cli (comando local) o file
      operation_id: login        # operationId en el OpenAPI
      # operation_path: "/login.post"  # alternativa: plantilla de ruta y método
      body_example: {user: admin}      # opcional: cuerpo inicial; si no, el example del OpenAPI
      bind: {}                   # valores de entrada fijos (ver bind)
      auth: {}                   # token bearer (ver auth)
      outputs: {}                # valores para pasos posteriores (ver outputs)
      cases: {}                  # qué variar en este paso (ver cases.md)
      oracles: []                # qué comprobar en este paso (ver oracles.md)
      print: true                # opcional: muestra la plantilla de la petición
      debug: true                # opcional: muestra cada petición antes de enviarla

    - id: render                 # un paso cli (ver cli.md)
      protocol: cli
      command: ["./app", "run"]  # programa y argumentos
      env:                       # entorno del proceso (no hereda el de Nadir)
        VAR: valor
```

**Nombres anteriores.** `adapters` y `adapter` siguen siendo válidos como alias de `protocols` y `protocol` (los ejemplos del repositorio los usan). En cada nivel se escribe un solo nombre. El campo opcional `format` de un paso solo admite `json`, el valor por defecto.

**Anclas de YAML.** Nadir lee YAML estándar, así que `&nombre` y `*nombre` repiten un bloque sin copiarlo: `body_example: &trio {…}` en un paso y `body_example: *trio` en los siguientes, o un mismo `expect: &never_valid {…}` en varios mutadores. La copia es exacta. `<<:` no combina bloques: Nadir no aplica esa extensión, así que en un `body_example` quedaría como una clave `<<` del JSON enviado.

**`max_path_chars`** (solo `protocol: http`, de 1 a 65 534, por defecto 4096) limita el largo de los valores **aleatorios** de parámetros de ruta: las mutaciones que parten del catálogo o de tus `values` pueden crecer mucho, y codificadas con `%XX` armarían URLs más largas de lo que el cliente HTTP acepta (65 534 bytes). Con 4096 siempre caben; hasta 5461 también, porque un carácter ocupa como mucho 12 bytes codificado. Por encima, algunos casos pueden salir como `unsendable` (petición no enviable, no un fallo del servicio). Súbelo para apuntar al límite de URL del servicio (muchos responden `414` a partir de 8 KB). No afecta a los generadores (`alpha`, `raw`…, que usan su `length`), a los casos enumerados ni a `http_raw`, que escribe la petición byte a byte y no tiene ese límite.

**`timeout_ms`.** Los tiempos de espera de HTTP, CLI y sus sondas de disponibilidad se expresan en milisegundos enteros, con un mínimo de 1.

**Campos desconocidos.** Un campo que Nadir no conoce, o uno mal escrito, es un error al validar: nunca se ignora en silencio.

**`base_url` y `remote`.** Sin `remote`, `base_url` tiene que ser una IP literal de loopback (`127.0.0.0/8` o `[::1]`); un nombre, incluido `localhost`, o cualquier otra IP se rechaza al validar, con un mensaje que lo dice. Con `protocols.http.remote: true` se acepta cualquier host, por nombre o por IP: `http://api.ejemplo.com:8080`, `http://10.0.0.5:3000`, o `https://…` con un certificado público. La línea existe porque Nadir envía casos agresivos (`malform`, `unconstrained`, firmas alteradas): salir de tu máquina tiene que ser una decisión escrita, no un error de tipeo. Dos cosas siguen siendo locales aunque haya `remote`: el bloque `target`, porque Nadir arranca ese proceso en tu máquina (con un `base_url` fuera de loopback, la validación lo rechaza), y `service.ready` de los pasos `cli`. `http_raw` habla solo `http` plano; resuelve el nombre una vez al empezar y prueba cada dirección que obtiene. Nadir no sigue redirecciones: un 3xx se registra como la respuesta de ese paso.

**HTTPS y `tls_skip_verify`.** Con un `base_url` `https://`, Nadir verifica el certificado del servidor contra las raíces públicas. Un certificado autofirmado, como el de un servicio de laboratorio, se rechaza, el caso base queda incompleto y el paso dice `transport_error (tls_failed, before_headers)`. Con `protocols.http.tls_skip_verify: true`, Nadir habla TLS sin verificar el certificado y lo avisa al empezar: `warning: TLS verification is off for https://…; the server's certificate is not checked`. Úsalo con servidores de prueba: junto a `remote: true`, la API key y los demás valores irían a un servidor cuya identidad nadie comprobó. Con un `base_url` `http://`, `tls_skip_verify` da error al validar. Las sondas de disponibilidad del bloque `target` usan la misma configuración. `http_raw` todavía no habla TLS: un paso `http_raw` con un `base_url` `https://` da error al validar. El cuerpo de una respuesta se lee hasta 256 KiB y lo que pasa de ahí se corta.

Cada paso debe elegir un selector. `operation_path: "/sign/{kid}.post"` selecciona la operación `POST` de la plantilla exacta `/sign/{kid}`, aunque el OpenAPI omita `operationId`. El método admite mayúsculas y minúsculas. Los valores de parámetros como `kid` se siguen pasando con `bind`.

## `exploration`: enumeración o fuzzing

```yaml
exploration:
  strategy: fuzz      # "enumerate" (por defecto) | "fuzz"
  duration_s: 60      # obligatorio con fuzz: plazo de ejecución activa, en segundos
  max_execs: 10000    # opcional (por defecto 10000): número máximo de casos aleatorios
  seed: 1             # opcional: semilla (distinta de 0); sin ella se elige una y se muestra
```

- **`enumerate`**: ejecuta el caso base, cada variante de los catálogos y los `cases.examples`, y termina.
- **`fuzz`**: hace lo mismo y después sigue con una **fase aleatoria** hasta que se agota `duration_s` (`Stop reason: DeadlineExpired`) o `max_execs` (`MaxExecsReached`). No hace falta el bloque `target`, pero con él Nadir también detecta si el servicio se cae.

El plazo de `duration_s` empieza después de preparar la configuración y la salida. Incluye el arranque del target, el caso base y las dos fases de exploración. Cada operación conserva su timeout propio si es más corto. Si el plazo vence entre casos, se conservan los resultados de los casos completos. Si interrumpe un caso, el paso queda registrado como `deadline_expired` y se conservan los pasos ya observados. La corrida queda inconclusa salvo que haya un hallazgo confirmado. La limpieza y la escritura final pueden continuar después del plazo.

**Cómo es un caso aleatorio.** Cada caso cambia partes de **un mismo paso** (una parte es un campo del cuerpo, una cabecera o un parámetro de ruta). Se arma en tres sorteos:

1. **Cuántas:** un número entre 1 y el total de partes distintas del paso (o `max_fields`, si lo pones), todos con la misma probabilidad.
2. **Cuáles:** esas partes, distintas y con la misma probabilidad cada una.
3. **Con qué mutador:** si una parte tiene varios mutadores (por ejemplo, dos `raw` con distinto `length` sobre `X-API-Key`), se sortea uno. La parte cuenta una sola vez.

Un caso de renombre de clave (`keys`) es aparte: cambia una sola clave y nada más. Con `N` partes, cada una entra en `(N+1)/(2N)` de los casos: con 3 partes, en 2 de cada 3. Si una parte bloquea a las demás (una key alterada da 401 antes de validar el resto), usa `max_fields: 1` o pon esa parte en un experimento aparte.

```yaml
exploration:
  strategy: fuzz
  duration_s: 60
  max_fields: 2      # opcional: como mucho 2 partes por caso (por defecto, todas)
```

En cuanto a los valores, el modo `alphanumeric` genera cadenas ASCII alfanuméricas con longitudes variables, y los modos `alpha`, `alphanum` y `raw` con `length` generan texto de su alfabeto con la longitud de su política. En los demás modos, cada valor sale de una de estas fuentes:
- un valor del catálogo del campo (incluidos los de `mode: schema` y tus `values`);
- una mutación de texto del valor base o de un valor del catálogo: insertar tokens peligrosos (`'`, `%s`, `{{7*7}}`, `../../`, `\0`, `\u202e`, números límite…), borrar o duplicar trozos, repetir el texto (hasta 100 000 caracteres), truncarlo o cambiar caracteres;
- un valor JSON extremo de cualquier tipo: enteros límite (`i64::MAX`, 2⁵³+1…), `1e308`, `5e-324`, cadenas largas, listas u objetos anidados.

En las cabeceras solo se envía ASCII visible, para que la petición se pueda construir.

**Retroalimentación por firmas.** La fase aleatoria no sortea a ciegas todo el tiempo. Cada caso deja una **firma**: por paso, si corrió o se saltó, el status (y el de cada copia, si es concurrente), los veredictos de sus reglas y, en un 4xx o 5xx con cuerpo JSON, la *clase de error* (sus claves y textos cortos, con los dígitos pasados a `0`; los textos de más de 80 caracteres se descartan, para que un eco del valor no cree una firma por caso). El corpus guarda, por firma, el último caso que la produjo, hasta 256 firmas.

- **Alterna:** un caso se sortea de cero, como siempre, y el siguiente se **deriva** de una entrada del corpus: le cambia la longitud a un campo de texto (de 1 a 4 caracteres, con el alfabeto de su modo), le hace de 1 a 3 ediciones chicas, vuelve a sortear un campo o suma otro campo (si `max_fields` lo permite).
- **Las listas quedan fuera:** un mutador que solo trae una lista (`mode: values` o `path`) no se sortea ni se deriva; da exactamente sus casos enumerados ([listas exactas](cases.md#mutators-catálogos-de-valores)).
- **Respeta el modo:** un campo con `flips` solo se vuelve a sortear, el texto no pasa del máximo de su `length` (sí puede caer en la longitud de referencia, que el generador evita), y los casos de `use: body` o de nombres de claves no se derivan. Si varios mutadores apuntan al mismo campo, vale el más restrictivo.
- **Para qué sirve:** como cada firma guarda su último caso, la derivación recorre el espacio de entradas en vez de quedarse en el primer ejemplo. Encuentra, por ejemplo, la longitud exacta que exige un perfil aunque el generador nunca la elija, y sigue explorando desde las entradas que el servicio sí acepta.
- **Determinista:** con la misma semilla y las mismas respuestas del servicio, la corrida es la misma.

**Reproducible.** Un caso sorteado se regenera a partir de la semilla y la iteración guardadas, así que `replay` envía lo mismo. Un caso derivado del corpus depende de lo que pasó antes en la corrida, así que guarda sus valores y `replay` los usa tal cual. En los dos casos, `replay` exige el mismo YAML, el mismo OpenAPI y los mismos archivos de mutación ([qué puede cambiar](capabilities.md#6-registros-y-replay)).

**Qué se guarda.** La fase aleatoria conserva hasta 200 casos en total. Toma hasta cinco muestras por regla y una muestra por combinación de código de salida y señal del target. Esa muestra de caída se guarda siempre, aunque ya se haya llegado a los 200, para que cada caída distinta tenga un caso que repetir con `replay`. Si se interrumpe un caso al vencer el plazo, puede guardarse dentro del mismo límite. Todas las ocurrencias de un hallazgo cuentan aunque ya exista una muestra. `run.json` incluye un resumen en `"fuzz"`: `seed`, `executed`, `kept`, `incomplete`, `responses` (por paso, cuántos casos terminaron en cada status o resultado), `signatures`, `corpus`, `derived` y, si se llenó el corpus, `unsaved_signatures`. La salida muestra:

```text
Enumeration cases: 7
Random cases: 386 (kept 5, seed 7)
Random responses · encrypt: 400 ×290, 200 ×96 · decrypt: skipped_after_refusal ×290, 200 ×96
Signatures: 6 · corpus 6 · 193 cases derived from the corpus
Findings: 1
Stop reason: DeadlineExpired
```

**Aviso de campaña desperdiciada.** Con 50 casos o más, si un paso HTTP que recibe mutaciones aceptó (2xx) menos del 5 % y esos rechazos no estaban declarados (un 4xx que una comprobación de status del paso aceptó, como `expect: refuses` o `one_of: [200, 400]`, cuenta como rechazo esperado), la salida lo dice: `warning: step 'encrypt' accepted 3% of random cases; most of the campaign tested refusals`. Casi todos los casos probaron rechazos, y conviene revisar los modos o los valores.

Si hubo casos aleatorios inconclusos y ningún hallazgo confirmado, la ejecución queda inconclusa y sale con código `2`.

Los casos aleatorios no llevan la regla implícita `schema:rejects-invalid`, porque Nadir no sabe si el valor mutado es válido. Encuentran errores a través de tus reglas, de `openapi` (5xx, status no documentados) y de las caídas del `target`.

## `max_cases`: el presupuesto

`max_cases` es el número máximo de ejecuciones del flujo, **contando el caso base**. Con `max_cases: 12` caben 1 caso base y 11 variantes o ejemplos. Con `strategy: fuzz`, `max_cases` solo limita la enumeración; `max_execs` limita la fase aleatoria y `duration_s` se comparte desde el arranque. Si se generan más casos enumerados que espacios disponibles, los que sobran no se ejecutan (en el orden de la enumeración, lo último es `malform` y `envar`; ver el [mapa de capacidades](capabilities.md#2-mutadores-por-protocolo)). No cuenta como error, pero Nadir lo avisa: el progreso muestra `Enumeration cases: 40/185 · max_cases runs 99` desde el principio, y el resumen dice `Enumeration cases: 99 of 185 (max_cases reached: 86 enumerated cases did not run; raise max_cases)`, aunque después siga la fase aleatoria y el motivo de parada final sea otro. El máximo permitido es 1000. Los casos se guardan como `cases/0000.json` … `cases/0999.json`.

## Referencias `${...}`

Dónde se pueden usar:
- **`bind`, `auth.bearer` y las `variants` de [`concurrent`](#concurrent-enviar-a-la-vez):** todas.
- **Valores de oráculos y de `expect` de mutadores** (`equals`, `one_of`, `not_equals`, `length_equals`, `contains`, `not_contains`): `${steps.<id>.outputs.<nombre>}` entero, de un paso anterior o del mismo ([comparar con otro paso](oracles.md#comparar-con-otro-paso)); `${case.id}` en `equals`.
- **`env` de un paso `cli`:** `${env.…}`, `${case.id}` y `${target.port}` ([cli.md](cli.md)).
- **Bloque `target`:** solo `${env.…}` y `${target.port}`.

| Referencia | Valor |
|---|---|
| `${env.NOMBRE}` | Variable de entorno `NOMBRE`; si no está definida, la ejecución falla. Úsala para contraseñas reales y no las escribas en el YAML. |
| `${env.NOMBRE:-valor}` | Usa el valor por defecto de esa referencia cuando la variable está ausente o vacía. Distintas referencias a la misma variable pueden declarar defaults distintos. El valor no puede contener `}`. Si la variable está en `hidden`, se ocultan los defaults que se usan. |
| `${case.id}` | UUID único de cada caso. Sirve para crear recursos que no choquen entre casos. |
| `${steps.<id>.outputs.<nombre>}` | Salida extraída de un paso **anterior**. |
| `${target.port}` | Puerto tomado de `base_url`. También se puede usar en `target.command` y `target.env`. |

Puedes combinar texto y referencias: `"${case.id}-user"`.

Los avisos de TLS y disponibilidad muestran solo el origen (esquema, host y puerto). Las URL de configuración no admiten credenciales embebidas.

## `target`: que Nadir arranque tu servicio

Este bloque es opcional y requiere `protocols.http`. Si lo defines, `nadir run` y `nadir replay` arrancan tu servicio antes del caso base, esperan a que esté listo y lo paran al terminar, también cuando hay un error.

`nadir validate` comprueba la configuración y las capacidades disponibles sin necesitar las credenciales del experimento. `nadir validate --runtime experimento.yaml` comprueba además las variables requeridas, expande el comando y el entorno del target y verifica su directorio de trabajo. La validación no arranca procesos, contacta el servicio ni crea resultados.

```yaml
target:
  command: ["python3", "-I", "../../tests/fixtures/python_api/server.py",
            "--port", "${target.port}", "--mode", "corrected"]
  ready:
    path: /health          # obligatorio, desde la raíz del origen
    timeout_ms: 10000      # por defecto 10000
  cwd: .                   # opcional; por defecto, la carpeta del YAML
  env:                     # opcional; se suman al entorno de Nadir
    LOG_LEVEL: debug
```

| Campo | Qué hace |
|---|---|
| `command` | Programa y argumentos. No pasa por una shell. `${target.port}` se sustituye por el puerto de `base_url`, y `${env.NOMBRE}` o `${env.NOMBRE:-valor}` por la variable de entorno. |
| `ready.path` | Ruta completa obligatoria. Nadir hace `GET` a la ruta indicada hasta recibir un status 2xx. De `base_url` usa el esquema, host y puerto. |
| `ready.timeout_ms` | Tiempo máximo de espera. Si se agota, Nadir para el proceso, informa de la última causa de la sonda si la hubo y sale con código `2`. |
| `cwd` | Directorio de trabajo, relativo al YAML, igual que `openapi`. Las rutas relativas de `command` (las que contienen `/`) también se resuelven desde ahí, así que el experimento funciona sin importar desde dónde ejecutes `nadir`. |
| `env` | Variables extra para el proceso. El proceso también hereda todas las variables de Nadir, como las contraseñas `${env.…}`. |
| `workdir.copy` | Arranca el proceso en una copia temporal en lugar de la carpeta del YAML. Ver [Estado aislado](#estado-aislado-workdir-y-restart). No se combina con `cwd`. |
| `restart` | `each_run` (por defecto): un arranque por corrida. `each_case`: un arranque, sobre una copia nueva, por cada caso. Requiere `workdir`. |

Declara `ready.path: /` si la sonda debe consultar la raíz. Con una `base_url` que termina en `/api`, `ready.path: /health` consulta `/health` y `ready.path: /api/health` consulta `/api/health`. La query de la sonda se puede declarar en `ready.path`.

Cómo se comporta:

- **Puerto ocupado.** Si ya hay algo escuchando en la dirección de `base_url`, Nadir se niega a arrancar y sale con `2`. Así nunca prueba por error un servicio viejo.
- **El servicio no arranca.** Si el proceso termina o no responde a tiempo, el error incluye las últimas 20 líneas de su stderr. Nadir retira el directorio reservado para esa corrida si sigue vacío.
- **El servicio se cae durante un caso.** Se registra un hallazgo `process_exit` con el código de salida o la señal y el paso en el que ocurrió, la ejecución se detiene (`Stop reason: ProcessExit`) y se muestran las últimas líneas de su stderr. Con `restart: each_case` no se detiene: el caso siguiente arranca un servicio nuevo. Una caída en el caso base siempre detiene la corrida. El caso se puede repetir con `nadir replay`, que arranca un servicio nuevo y sale con `1` si se vuelve a caer.
- **Al terminar.** Nadir envía SIGTERM al grupo del target y puede esperar hasta dos segundos antes de usar SIGKILL. Si ya venció `duration_s`, usa SIGKILL directamente.
- **Secretos.** En los extractos de stderr, el valor de cada variable de [`hidden`](#hidden-qué-se-oculta) se reemplaza por `[hidden]`; el resto de la línea se conserva.
- **Salida estándar.** stdout del proceso se descarta; solo se captura stderr (los últimos 64 KiB).

Nadir inicia el target en su propio grupo de procesos. En Linux, limpia los procesos que quedan en ese grupo cuando termina el líder.

> `target.coverage` sigue sin estar disponible. `validate`, `run` y `replay` lo rechazan con código `2`.

### Estado aislado: `workdir` y `restart`

Sin `workdir`, el servicio corre en la carpeta del YAML: lo que escribe un caso (una base de datos, una clave nueva, un token consumido) lo ve el caso siguiente, y queda escrito para las corridas futuras. Con `workdir`, Nadir copia los archivos listados a un directorio temporal privado (`0700`, porque suele llevar secretos) y arranca el servicio ahí. Al terminar, lo borra.

```yaml
target:
  command: ["./app", "serve"]      # ./app se busca junto al YAML; no hace falta copiarlo
  ready: { path: /healthz/ready }
  workdir:
    copy:
      - .env
      - keys.json
      - .master_key
      - app.sqlite3
      - { from: app-config.json, to: config.json }
  restart: each_case
```

- **`copy`** usa la misma forma que [`workdir.copy` en `cli`](cli.md). Cada `from` identifica un archivo y cada `to` una ruta relativa sin `..`. Los destinos deben ser distintos y ningún destino puede ser el directorio padre de otro. El servicio busca las copias mediante rutas relativas a su directorio de trabajo.
- **`restart: each_run`** (por defecto): una copia y un arranque por corrida. Los casos comparten estado entre sí, pero no con la carpeta del YAML ni con otras corridas.
- **`restart: each_case`:** antes de cada caso (no antes del base, que usa el primer arranque), Nadir para el servicio, borra la copia, crea otra y espera a `ready`. Cada caso empieza desde los mismos archivos. Cuesta un arranque por caso, así que úsalo cuando los casos escriben y uno puede romper al siguiente (por ejemplo, una clave pasada a `destroyed`).
- **Si un reinicio falla** (no queda listo a tiempo o la copia falla), la corrida se detiene con `Stop reason: TargetRestartFailed`, muestra el error con el extracto de stderr y sale con código `2`. Los casos anteriores se guardan.
- **`replay`** arranca con una copia nueva y verifica las huellas de los archivos de estado antes del arranque. Un archivo cambiado o ausente devuelve código `2`. Con `restart: each_run`, el replay empieza desde los archivos iniciales de la corrida. Para que cada caso parta de esos archivos también en `run`, usa `restart: each_case`.
- **`program_files`** es una lista opcional dentro de `target.workdir`. Identifica por su ruta de destino los archivos copiados que forman parte del programa bajo prueba y pueden actualizarse entre `run` y `replay`. Por ejemplo, `program_files: [server.py]` permite actualizar ese script. Los demás archivos de `copy` se registran como insumos de estado.
- **`run.json`** lo dice en `target_state_policy`: `best_effort` (sin `workdir`), `fresh_each_run` o `fresh_each_case`. Al empezar, la salida dice `Target ready: pid … (state: fresh_each_case)`.

## `bind`: entradas fijas

```yaml
bind:
  body.user: "admin"                                  # campo del cuerpo JSON
  body.metadata.source: nadir                         # campos anidados con puntos
  body.template_id: "${steps.get_template.outputs.template_id}"
  path.reference: "${case.id}"                        # parámetro de ruta /records/{reference}
  header.X-Request-Source: nadir                      # cabecera
```

- `body_example` permite declarar el cuerpo JSON inicial en el paso. Si se omite, Nadir usa el `example` del `requestBody` del OpenAPI cuando existe. Los valores de `bind` se aplican encima, y los campos que solo aparecen en el ejemplo se pueden mutar.
- Todos los parámetros de ruta obligatorios (`{id}`) deben tener un `bind` de tipo `path.`.
- Los valores pueden ser cadenas, números, booleanos, listas u objetos JSON.
- **Tipo de una referencia:** un valor que es **entero** una referencia (`body.shares: "${steps.split.outputs.shares}"`) conserva el tipo JSON de lo que referencia: una lista sigue siendo lista y un número sigue siendo número. Con texto alrededor (`"Bearer ${…}"`) el resultado es siempre texto.
- **Índices:** en `body.<ruta>`, un número elige un elemento de una lista que ya existe en el cuerpo (`body.shares.0`, `body.items.1.ref`) y `*` los elige todos (`body.items.*.profile`). El elemento tiene que existir en el `body_example` (o en el ejemplo del OpenAPI): un índice fuera de la lista no escribe nada. Para enviar tres elementos que vienen de otros pasos, declara una lista de tres en `body_example` y reemplaza cada uno con su `bind`.
- **No se puede mutar un campo del cuerpo que tenga `bind`,** salvo que el `bind` sea entero una salida de un paso anterior (abajo). Nadir lo rechaza para que la variante sea inequívoca. Los campos se comparan por segmentos: `bind: body.metadata` choca con un mutador sobre `metadata.source`, pero `body.subtitle` no choca con `title`. Las cabeceras y los parámetros de ruta **sí** se pueden mutar aunque tengan `bind`: el caso base envía el valor del `bind` y cada caso mutado lo reemplaza (ver [`http`](cases.md#http-cabeceras-y-parámetros-de-ruta)).

### Mutar lo que devolvió un paso anterior

Un flujo puede tener pasos limpios y un último paso que altera lo que recibió. Por ejemplo, firmar y verificar la firma corrupta: `sign` y la verificación base se envían tal cual, y los casos de `verify` cambian la firma que devolvió `sign` en ese mismo caso.

```yaml
- id: sign
  protocol: http
  operation_path: "/sign/{kid}.post"
  outputs:
    signature: { from: response.body.signature, when_status: 200 }
- id: verify
  protocol: http
  operation_path: "/sign/verification.post"
  bind:
    body.signature: "${steps.sign.outputs.signature}"
  cases:
    mutators:
      - use: json
        fields: [signature]
        mode: base64url
        flips: { min: 1, max: 3, each: 4 }
        expect: { when: { select: response.status, equals: 200 }, select: response.body.valid, equals: fail, kind: security }
```

- **Qué `bind` se puede mutar:** uno que es entero `"${steps.<id>.outputs.<nombre>}"`. Un literal (usa `body_example`), uno compuesto (`"Bearer ${…}"`) o uno de `${env.…}` siguen dando error. En `header.*` y `path.*` ya se podía mutar cualquier `bind`.
- **Los modos que reemplazan el valor** (catálogos, `schema`, `values`, `path`, generadores con `length`) lo reemplazan por completo. `alphanum` sin `length` no conoce el largo del original y lo toma como 0.
- **`flips`** se aplica al enviar, sobre el valor que recibió el caso (ver [`flips`](cases.md#flips-cambiar-n-caracteres-del-valor-original)).
- **Una salida `secret: true` no admite `flips`,** porque el secreto alterado ya no se oculta como `[hidden]` y se vería casi entero. Los modos que lo reemplazan sí se aceptan.
- **Si el paso anterior falla** y no deja la salida, el paso que la usa no se envía en ese caso, como con cualquier `bind` a una salida.

## `auth`: autenticación

```yaml
auth:
  bearer: "${steps.login.outputs.token}"
```

Envía `Authorization: Bearer <token>`. La operación debe declarar `security: [bearerAuth: []]` en el OpenAPI. Si no la declara, la validación falla.

## `outputs`: pasar datos entre pasos

```yaml
outputs:
  token:
    from: response.body.access_token   # selector de respuesta
    when_status: 200                   # opcional: solo se extrae con este status
    secret: true                       # opcional: su valor sale como [hidden]
```

**Lo enviado: `from: request.body.<ruta>` o `request.path.<nombre>`.** Toma el valor que salió en la petición de ese caso, después de los `bind` y de las mutaciones: con un `json` sobre `plaintext`, cada caso guarda el `plaintext` que envió. Sirve para [comparar con otro paso](oracles.md#comparar-con-otro-paso) (`encrypt` → `decrypt`) o para reenviar lo mismo en un `bind`. Solo en pasos `http`. Si el cuerpo no salió como JSON (un caso de `use: body` o de `syntax`), la salida no existe. `request.header.*` no se admite, para que una cabecera como la API key no se copie a un valor que se puede imprimir.

`when_status` solo se admite en pasos `http`. Acepta un entero entre 100 y 599 o una lista no vacía de esos enteros, como `[200, 201]`. Omite el campo para extraer el valor con cualquier status. Un `null` explícito es inválido.

**Cuando falta una salida.** Un paso que usa en `bind` o `auth` una salida que no llegó no se envía. Hay dos casos, y el registro los distingue:

- **Rechazo esperado.** El paso productor recibió un `4xx` fuera de `when_status` y una comprobación de rechazo o de estado HTTP pasó. Por ejemplo, una variante puede declarar `expect: refuses` o un ejemplo puede esperar `400`. El consumidor y sus dependientes quedan `skipped (a previous step refused the input)`, con oráculos `skipped`.
- **Salida requerida ausente.** Un `4xx` sin una comprobación que lo confirme, un `5xx`, un timeout o una respuesta sin el campo necesario dejan al consumidor como `skipped (required output unavailable)`. Sus oráculos quedan `inconclusive` y el caso cuenta como incompleto. La ejecución devuelve código `2` si tampoco hay un hallazgo confirmado.

Por eso, en una salida que otro paso necesita, conviene declarar `when_status` con los status de éxito.

`secret: true` es la forma de ocultar un valor que no viene de una variable de entorno, como el token de un login. Su valor sale como `[hidden]` donde aparezca, y las respuestas de los pasos que lo usan en un `bind` no se copian a la evidencia.

## `concurrent`: enviar a la vez

Un paso `http` con `concurrent` envía varias peticiones **al mismo tiempo**, para buscar carreras: un token de un solo uso aceptado dos veces, dos transiciones que se pisan, un `reload` mientras se cifra. Nadir arma todas las peticiones antes, las retiene detrás de una barrera y las suelta juntas, cada una con su propia conexión.

```yaml
- id: race-decode
  operation_path: "/token/decode.post"
  bind: { body.token: "${steps.once.outputs.token}" }
  concurrent: { copies: 8 }                 # 8 copias idénticas

- id: race-lifecycle
  operation_path: "/lifecycle/{kid}.post"
  concurrent:
    variants:                               # una copia por elemento
      - { body.status: disabled }
      - { body.status: retired }

- id: reload                                # pasos consecutivos del mismo group, a la vez
  operation_path: "/keys/reload.post"
  concurrent: { group: reload-while-encrypting }
- id: encrypt
  operation_path: "/symmetric/encrypt/{kid}.post"
  concurrent: { group: reload-while-encrypting, copies: 4 }
```

| Opción | Qué hace |
|---|---|
| `copies: N` | N copias idénticas, de 2 a 32. |
| `variants: [ {…}, … ]` | Una copia por elemento. Cada elemento agrega o reemplaza `bind` del paso (mismas claves y valores que `bind`, incluidas las referencias). Hasta 32. |
| `group: <nombre>` | Los pasos **consecutivos** con el mismo `group` salen a la vez. El grupo admite hasta 32 copias en total, incluidas las copias implícitas de los pasos que solo declaran `group`. Las salidas de otro paso del mismo grupo aún no están disponibles. |

- **Mutaciones:** las del caso se aplican a todas las copias del paso variado.
- **Validación de entorno.** `validate --runtime` y `run` comprueban los enlaces efectivos de cada copia antes de enviar peticiones. Si falta una variable obligatoria, el error identifica el paso y el número de copia.
- **Oráculos:** `response.*` se evalúa en **cada copia**. Pasa si todas pasan, y falla en la primera que falla (`observed` dice `element 2: …`, el índice de copia). `responses[*].<selector>` da la lista en orden de copia, para juzgar el conjunto; por ejemplo, contar con [`count`](oracles.md#concurrencia-responses-y-count) cuántas copias recibieron 200.
- **Salidas:** con varias copias, `response.*` sería ambiguo, así que `from` tiene que usar `responses[*]…`. Da la lista de las copias cuyo status cumple `when_status`.
- **Salidas sensibles.** Si alguna copia usa un output sensible en su entrada efectiva, Nadir oculta en los diagnósticos los datos de respuesta del paso y trata sus outputs como sensibles. El registro conserva el código HTTP de cada copia en `copies`.
- **Caso incompleto:** si alguna copia no obtuvo respuesta, el caso cuenta como incompleto, igual que un paso sin respuesta.
- **Registro:** cada paso guarda `copies: [{outcome, status}]`. `print` muestra `concurrent: 8 copies` o `concurrent: 2 variants (body.status)`.
- **`replay`** vuelve a enviar las copias a la vez, pero **una carrera puede no repetirse**; la salida lo avisa (`concurrent step: a race may not reproduce on replay`). Si el servicio guarda estado, combínalo con [`restart: each_case`](#estado-aislado-workdir-y-restart).
- **Límites:** solo pasos `http`; no se combina con `debug` (inspeccionar es de a una petición).

## `hidden`: qué se oculta

Nadir solo oculta lo que declaras. `hidden` lista **variables de entorno**, y el valor de cada una se muestra como `[hidden]` donde aparezca:

```yaml
experiment:
  hidden: [NADIR_APP_API_KEY]
```

- **Por valor:** se busca el valor real en la pantalla de `debug`, las respuestas, los archivos de caso y crashes, `run.json`, la salida de `replay` y el extracto de stderr del servicio. Una key que altera el fuzzer no es ese valor, así que se ve en claro: en `debug`, el caso base muestra `X-API-Key: [hidden]` y los casos mutados muestran la key enviada.
- **Valor por defecto:** si la variable no está definida y se usa `${env.X:-valor}`, se oculta `valor`.
- **Validación:** cada nombre tiene que usarse en algún `${env.NOMBRE}` (`bind`, `auth`, `target.command` o `target.env`) y no puede repetirse. Así una errata no deja un secreto visible.
- **Valores cortos:** un valor de menos de 4 caracteres da un aviso (`warning: hidden variable …`) y no se oculta, porque taparía texto por todas partes.
- **Sin `hidden` ni `secret: true`, no se oculta nada.** Tampoco `Authorization`: si el token viene de un login, márcalo con `secret: true`; si viene de una variable, añádela a `hidden`.
- **Un secreto escrito en el YAML** (`bind: header.X-Key: "abc123"`) no se puede ocultar. Pásalo a una variable: `"${env.X_KEY}"` y `hidden: [X_KEY]`.
- `print` nunca muestra valores reales: las referencias salen como `{{env.X}}`.
