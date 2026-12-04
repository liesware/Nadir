# `oracles`: qué se considera un error

Un oráculo es una regla que Nadir comprueba en la respuesta de un paso: "el status es 200", "el cuerpo cumple el esquema", "el registro no existe". Cada paso declara los suyos en `oracles`, y cada regla que falla es un hallazgo.

Los oráculos de un paso se evalúan en el caso base y en cada variante. La excepción son los casos que rompen la entrada a propósito (`malform`, `body`, `envfile`, `envar` con `mode: spec`) y los de un mutador con [`expect`](cases.md#expect-lo-que-deben-dar-los-casos-de-un-mutador): en el paso que cambia, a esos casos los juzga su [regla implícita](capabilities.md#4-reglas-implícitas) en lugar de tus oráculos, porque un `equals: 200` pensado para la entrada buena fallaría con la rota.

| `use` | Qué comprueba | Falla cuando |
|---|---|---|
| `openapi` | Comprobación básica de conformidad | El status es **5xx** (categoría `ServerError`), aunque el OpenAPI lo documente; o el status **no está documentado** en las `responses` de la operación (una respuesta `default` documenta todos); o la respuesta dice ser JSON (`Content-Type`) pero no se puede parsear (categoría `Conformance`). **No** valida contra el esquema. |
| `openapi_schema` | Validación estricta de la respuesta | El cuerpo no cumple el JSON Schema del OpenAPI para ese status, o hay cuerpo cuando no debería haberlo. |
| `assert` | Una condición sobre un valor de la respuesta | La condición `expect` no se cumple. |
| `record_absent` | Que un recurso **no** exista (útil en seguridad) | El status es 200 y `record_reference` tiene un valor no nulo. Con 404 pasa; con cualquier otro status es `inconclusive`. |

Cada regla necesita un `id` único dentro de su paso, porque ese `id` nombra el hallazgo. La única excepción es `openapi`, cuyo `id` por defecto es `openapi`. `nadir validate` rechaza una regla sin `id`, un `id` repetido y un `kind` distinto de `security` o `check`. Una regla `assert` con `kind: security` que falla es un hallazgo `Security`; sin `kind`, o con `check`, es `Assertion`.

Campos comunes:

```yaml
oracles:
  - use: openapi                  # el id por defecto es "openapi"

  - id: login-succeeds            # obligatorio en todas las demás reglas y único por paso
    use: assert
    setup: true                   # si falla en el caso base, se detiene todo
    select: response.status
    expect:
      equals: 200

  - id: accepted-create-persists
    use: assert
    when:                         # solo se evalúa si se cumple la condición
      select: steps.post_record.response.status
      equals: 201
    select: response.body.reference
    expect:
      equals: "${case.id}"

  - id: rejected-create-does-not-persist
    use: record_absent
    kind: security                # solo "security" o "check"; otro valor es un error
    when:
      select: steps.post_record.response.status
      equals: 422
    record_reference: response.body.reference
```

Una regla `use: assert` requiere `select` y `expect`. Declara exactamente una de las siguientes opciones en `expect`:

| Opción | Pasa si… |
|---|---|
| `equals: <valor>` | el valor es igual. `null` se compara literalmente, y `"${case.id}"` se sustituye. |
| `one_of: [a, b, c]` | el valor es uno de la lista, que debe tener al menos un elemento. |
| `not_equals: <valor>` | el valor existe y es distinto. Si el campo no existe, falla igual que `equals`. |
| `matches: "<regex>"` | el valor es texto y la regex aparece en él. **Busca, no ancla:** para exigir todo el texto, usa `^…$`. Sintaxis del crate `regex` de Rust (tiempo lineal, sin retroceso); `(?m)` hace que `^` y `$` valgan por línea. |
| `length_equals: N` | la longitud del valor es N: caracteres Unicode en un texto, elementos en una lista. Un número u objeto no tiene longitud y falla. |
| `contains: <valor>` | un texto contiene ese texto, o una lista contiene ese elemento. |
| `not_contains: <valor>` | un texto no contiene ese texto, o una lista no contiene ese elemento. Si el campo no existe, o no es un texto (con un valor de texto) ni una lista, falla. Sirve para pedir que una respuesta no repita un secreto: `select: response.body.token`, `not_contains: "${steps.encode.outputs.sent}"`. |
| `exists: true` | el campo existe (aunque sea `null`). |
| `absent: true` | el campo no existe. |

Si `select` apunta a una respuesta que no existe (timeout o conexión cortada), el veredicto es `inconclusive`: nunca pasa ni falla por falta de datos.

```yaml
- id: token-prefix
  use: assert
  select: response.body.token
  expect: { matches: "^tok_nadir[A-Za-z0-9_-]+$" }

- id: metrics-exposed
  use: assert
  select: response.text            # el cuerpo como texto, aunque no sea JSON
  expect: { matches: "(?m)^app_http_requests_total" }
```

En el registro, `expected` dice `matches /^tok_/`, `length 16` o `contains "…"`. Una regex inválida da error al validar, con el motivo.

### Comparar con otro paso

En `equals`, `one_of`, `not_equals`, `length_equals`, `contains` y `not_contains`, un valor puede ser la salida de un paso **anterior o del mismo paso**: `"${steps.<id>.outputs.<nombre>}"`, entero, sin texto alrededor. Las salidas de un paso se extraen antes de evaluar sus oráculos, así que un paso puede compararse con lo que él mismo envió: `length_equals: "${steps.encrypt.outputs.sent}"` comprueba que un cifrado que conserva el formato devuelva un texto del mismo largo que el que recibió en ese caso. `matches` no acepta referencias: es un patrón. Se compara con el valor de **ese caso**, así que sirve con mutadores: si un `json` cambia el `plaintext` de `encrypt`, cada caso compara con lo que envió. Con una salida [`from: request.body.*`](experiment.md#outputs-pasar-datos-entre-pasos), el valor es el que salió en la petición.

```yaml
- id: encrypt
  operation_path: "/symmetric/encrypt/{kid}.post"
  body_example: { plaintext: "hola" }
  outputs:
    sent:      { from: request.body.plaintext, when_status: 200 }   # lo enviado en este caso
    timestamp: { from: response.body.timestamp, when_status: 200 }
    kid:       { from: response.body.kid, when_status: 200 }
    message:   { from: response.body.message, when_status: 200 }
    nonce:     { from: response.body.message.nonce, when_status: 200 }
  cases:
    mutators:
      - { use: json, fields: [plaintext], mode: edge_cases }

- id: decrypt
  operation_path: "/symmetric/decrypt.post"
  bind:
    body.timestamp: "${steps.encrypt.outputs.timestamp}"
    body.kid: "${steps.encrypt.outputs.kid}"
    body.message: "${steps.encrypt.outputs.message}"
  oracles:
    - id: round-trip
      use: assert
      when: { select: response.status, equals: 200 }   # un rechazo no es un fallo de la ida y vuelta
      select: response.body.plaintext
      expect:
        equals: "${steps.encrypt.outputs.sent}"

- id: encrypt-again
  operation_path: "/symmetric/encrypt/{kid}.post"
  bind:
    body.plaintext: "${steps.encrypt.outputs.sent}"
  oracles:
    - id: fresh-nonce
      use: assert
      kind: security
      select: response.body.message.nonce
      expect:
        not_equals: "${steps.encrypt.outputs.nonce}"
```

- **Sin el valor:** si la salida no llegó en ese caso (el paso falló, o `when_status` no coincidió), el veredicto es `inconclusive` con `expected value from a previous step's output is unavailable`. En el registro, `expected` dice `${steps.encrypt.outputs.sent} (unavailable)`.
- **En el registro,** `expected` muestra el valor de ese caso (`not "…"` con `not_equals`, `length of ${steps.encrypt.outputs.sent} (16)` con `length_equals`). Si la salida es `secret: true`, `expected` y `observed` salen `[hidden]`.
- **Validación:** el paso tiene que ser anterior (o el mismo) y declarar esa salida. Se rechazan un valor con texto alrededor (`"x-${steps.…}"`), una referencia mal escrita que empieza con `${steps.` y `${env.…}` o `${target.port}`, para que un secreto no termine en `expected`. Un texto como `"${7*7}"` sigue siendo un literal.
- **En el `expect` de un mutador** valen las mismas referencias y las mismas reglas de validación.
- **`replay`** vuelve a correr los pasos anteriores y compara con los valores nuevos.

### Concurrencia: `responses[*]` y `count`

En un paso con [`concurrent`](experiment.md#concurrent-enviar-a-la-vez), `responses[*].<selector>` (`responses[*].status`, `responses[*].body.token`, `responses[*].header.X`, `responses[*].text`) da la lista del selector en cada copia, en orden de copia. Una copia sin respuesta, o sin ese valor, aporta `null`, para que contar statuses siga teniendo sentido. Desde otro paso: `steps.<id>.responses[*]…`. Con `responses[*]` el oráculo se evalúa una vez, sobre el conjunto; con `response.*`, en cada copia.

**`count: { matching: { <condición> }, equals | at_most | at_least: N }`** cuenta los elementos de una lista que cumplen la condición interna (cualquiera de la tabla, salvo `each` y `count`). Sirve para cualquier lista, no solo para copias.

```yaml
- id: single-use
  use: assert
  kind: security
  select: "responses[*].status"
  expect: { count: { matching: { equals: 200 }, at_most: 1 } }
```

En el registro, `expected` dice `count of 200: at most 1` y `observed`, cuántos encontró.

### Listas: `[*]` y `each`

`[*]` en una ruta JSON (`response.body.items[*].ciphertext`, `request.body.items[*].plaintext`, `process.stdout_json.rows[*].id`) selecciona **todos los elementos** y da la lista de los valores, en orden. Con varios `[*]` (`a[*].b[*]`), la lista se aplana.

- **Estricto:** si a algún elemento le falta el campo, o en esa posición no hay una lista, el valor queda **ausente** (`exists` falla y `absent` pasa). Una lista vacía da `[]`.
- **Lista contra lista:** `equals` compara la lista entera. Así se comprueba una ida y vuelta batch: `select: response.body.items[*].plaintext` con `equals: "${steps.encrypt.outputs.sent}"`, donde `sent` es `from: request.body.items[*].plaintext`.
- **`each: { <condición> }`** aplica una condición a **cada elemento** del valor seleccionado, que tiene que ser una lista (si no lo es, falla). Vale cualquiera de las condiciones de la tabla, salvo otro `each`. Una lista vacía pasa: para exigir elementos, agrega `length_equals` en otro oráculo.
- **Emparejado por posición:** dentro de `each`, una referencia a una salida tomada con `[*]` compara el elemento *i* con el elemento *i* de esa salida. Si las listas tienen distinto largo, falla. Una referencia a una salida sin `[*]` se compara entera con cada elemento.

```yaml
- id: encrypt
  operation_path: "/encrypt/batch.post"
  body_example:
    items: [{ref: a, plaintext: "123456"}, {ref: b, plaintext: "12-34-56"}]
  outputs:
    sent:  { from: "request.body.items[*].plaintext", when_status: 200 }
    items: { from: response.body.items, when_status: 200 }
  oracles:
    - id: same-length                       # cada ciphertext, con la longitud de su plaintext
      use: assert
      select: "response.body.items[*].ciphertext"
      expect: { each: { length_equals: "${steps.encrypt.outputs.sent}" } }
    - id: digits-only
      use: assert
      select: "response.body.items[*].ciphertext"
      expect: { each: { matches: "^[0-9-]+$" } }
- id: decrypt
  operation_path: "/decrypt/batch.post"
  bind: { body.items: "${steps.encrypt.outputs.items}" }
  oracles:
    - id: round-trip
      use: assert
      select: "response.body.items[*].plaintext"
      expect: { equals: "${steps.encrypt.outputs.sent}" }
```

En el registro, `expected` dice `each: length of ${steps.encrypt.outputs.sent}` y `observed` dice `element 1: "…"`: el primer elemento que falló, con su índice desde 0.

Nadir comprueba los selectores contra el protocolo del paso observado. Los pasos HTTP y `http_raw` exponen datos de respuesta y los pasos CLI exponen datos de proceso. En una referencia a otro paso se aplica el protocolo de ese paso.

## Selectores

**Entrada** (en `bind`): `body.<a.b.c>`, `path.<nombre>`, `header.<Nombre>`.

**Petición enviada** (solo en `outputs.from`, en pasos `http`): `request.body.<ruta>` y `request.path.<nombre>`. Ver [`outputs`](experiment.md#outputs-pasar-datos-entre-pasos).

**Respuesta** (en `select`, `from`, `when.select`, `record_reference`):

| Selector | Significado |
|---|---|
| `response.status` | Código HTTP del paso actual |
| `response.header.Content-Type` | Cabecera de respuesta |
| `response.body.items[0].id` | Ruta JSON: puntos para claves y `[n]` para índices |
| `response.body.items[*].id` | La lista de ese campo en todos los elementos ([listas](#listas--y-each)) |
| `responses[*].status` | En un paso `concurrent`, la lista de ese valor en cada copia ([concurrencia](#concurrencia-responses-y-count)) |
| `response.text` | El cuerpo entero como texto (UTF-8; los bytes inválidos se reemplazan), para respuestas que no son JSON como `/metrics`. Un cuerpo vacío es `""` |
| `steps.<id>.response.<...>` | Lo mismo, pero de un paso **anterior** (solo en oráculos) |

Los pasos `cli` exponen `process.*`, entre ellos `process.stdout_json.<ruta>`: un campo de la salida estándar leída como JSON. Están en [`protocol: cli`](cli.md).
