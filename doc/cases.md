# `cases`: qué variar

Hay dos mecanismos, y se pueden usar juntos.

## `mutators`: catálogos de valores

**`json`**: varía campos del cuerpo JSON.

```yaml
cases:
  mutators:
    - use: json
      fields: [title, metadata.source]   # campos del body; los anidados con puntos
      mode: schema                       # edge_cases (por defecto) | unconstrained | schema | values | alpha | alphanum | num | raw | hex | base64url
      values: ["../../etc/passwd", 0, {"a": [1]}]   # opcional: tus propios valores, de cualquier tipo
```

**Listas en `fields`.** Un número indexa una lista y `*` toma todos sus elementos: `items.1.plaintext` cambia solo el segundo y `items.*.plaintext` cambia todos.

- **Con `*`:** un valor (catálogo, `values`, `path`, generador) se escribe en cada elemento; `absent` quita el campo de cada uno; `flips` cambia las mismas posiciones en el texto **propio** de cada elemento. El valor de referencia para `length` es el del primer elemento.
- **Esquema:** `mode: schema` y los catálogos usan el esquema del elemento (`items.items` en el OpenAPI).
- **Validación:** el `*` o el índice tiene que caer sobre un `type: array` del esquema de la petición. Si el `body_example` trae esa lista, un índice tiene que estar dentro de ella, y con `*` tiene que tener al menos un elemento (si no, el caso sería igual al base). En un caso, si la lista no tiene ese elemento (por ejemplo, porque un `bind` la cambió), el caso es un error de entrada: `'body.items.5.plaintext' is not in this case's body`.
- La lista entera se puede mutar con `fields: [items]` (`mode: schema` da `[]` y `maxItems + 1` elementos) o reemplazar con un `bind` a la salida de otro paso (`body.items: "${steps.encrypt.outputs.items}"`).

| `mode` | Valores que prueba | ¿Se puede reproducir con `replay`? |
|---|---|---|
| `schema` | Valores derivados del esquema de cada campo en el OpenAPI (ver la tabla siguiente). El campo tiene que existir en el esquema de la petición; si no, la validación falla. | Sí |
| `alphanumeric` | Con `strategy: fuzz`, genera cadenas ASCII alfanuméricas de hasta 256 caracteres. Incluye la cadena vacía, longitudes alrededor de la del valor base y longitudes aleatorias. La enumeración solo usa los `values` explícitos. | Sí |
| `alpha` / `alphanum` | Con `strategy: fuzz`, genera letras ASCII o letras y dígitos ASCII, respectivamente. Con una política de longitud, el generador elige con igual probabilidad una longitud menor o mayor que la del campo. `alphanum` equivale a `alphanumeric`. | Sí |
| `raw` | Con `strategy: fuzz`, genera cualquier carácter: la mitad ASCII imprimible (con signos de puntuación y espacio), una quinta parte controles (`\u0000`–`\u001F` y `\u007F`, incluidos tabulador y salto de línea) y el resto Unicode que suele romper validaciones: acentos, alfabetos de derecha a izquierda, CJK, emoji fuera del BMP, caracteres combinantes, espacios de ancho cero, `\u202E`, BOM, separadores de línea, no-caracteres (`\uFFFF`, `\u{10FFFF}`). Necesita una política de longitud, igual que `alpha`. | Sí |
| `num` | Con `strategy: fuzz`, genera solo dígitos ASCII, con la misma política de longitud que `alpha` y `raw` (`length` o el `minLength`/`maxLength` del esquema). En `json` viaja como texto (`"98765"`): los tipos numéricos (`1.5`, desbordamientos) los cubre `mode: schema`. | Sí, desde la semilla |
| `hex` / `base64url` | Con `strategy: fuzz`, genera dígitos hexadecimales en minúscula (`0-9a-f`) o el alfabeto de base64url (`A-Z a-z 0-9 - _`), con la misma política de longitud que `alpha`. Pensados para `flips` sobre hashes, claves y firmas. | Sí, desde la semilla |
| `edge_cases` (por defecto) | `""` (vacío), `"a"×200`, `"A"×200`, `"测试"` (Unicode), `"RESERVED"` | Sí |
| `unconstrained` | `""`, `"a"×200`, `"\u0000"`, `"A"×65536`, `"</script>"`, `"' OR '1'='1"`, `"${}"`, `"null"` | Sí. Cada valor tiene un nombre estable en el caso guardado: `empty`, `long_lowercase`, `nul_byte`, `huge_uppercase`, `script_tag`, `sql_quote`, `template_syntax`, `null_string` |
| `schema_valid` | Alias antiguo de `edge_cases`. Muestra un aviso. | Sí |

### `flips`: cambiar N caracteres del valor original

Con un modo generador (`alpha`, `alphanum`, `num`, `raw`, `hex` o `base64url`), `flips: N` no genera un valor nuevo: toma el valor original del campo y reemplaza exactamente N caracteres, en posiciones distintas elegidas al azar, por caracteres del alfabeto del modo. La longitud no cambia, así que el valor sigue pareciéndose al válido y llega más lejos que uno inventado: una firma con 2 caracteres cambiados pasa los controles de formato y tiene que fallar en la verificación.

```yaml
    - use: json
      fields: [signature]
      mode: base64url      # el alfabeto de los caracteres nuevos
      flips: 2             # exactamente 2 por caso, hasta 4096
```

- **Cada carácter nuevo es distinto del que reemplaza.** En `hex`, `a` y `A` cuentan como el mismo carácter, así que nunca se cambia uno por el otro.
- **Un original más corto que N** se cambia entero. Si el campo no tiene un valor de texto conocido (en `http`, sin un `bind` literal ni un ejemplo), se generan N caracteres.
- **No admite `length`**, porque conserva la del original.
- **En `use: body`**, `flips` reemplaza caracteres del texto completo, sin insertar ni borrar, en lugar de las ediciones de `edits`.
- **Un valor que viene de otro paso** (un `bind` a `${steps.<id>.outputs.<nombre>}`) se conoce recién en ese caso, después de los pasos anteriores. Nadir guarda qué posiciones cambiar y las aplica al enviar, sobre el valor que recibió ese caso: cada caso corrompe su propia firma recién emitida. Sobre un valor vacío, cada cambio escribe un carácter del alfabeto, como con un campo sin valor. Si el valor no llegó (el `bind` no se resolvió), el caso es un error de entrada: `'body.signature' has no value to edit`. `print` lo dice (`replaces 1 to 3 characters of the value from ${steps.sign.outputs.signature}`), y la línea de cambio no muestra el valor: `body.signature: 2 characters flipped (value from ${steps.sign.outputs.signature})`. Con `replay`, Nadir vuelve a correr los pasos anteriores y aplica las mismas posiciones al valor nuevo: repite el ataque, no los mismos bytes. Ver [`bind`](experiment.md#bind-entradas-fijas).

**Un número, un rango o un recorrido.** `flips` admite tres formas:

```yaml
      flips: 2                            # aleatorio: exactamente 2 por caso
      flips: { min: 2, max: 4 }           # aleatorio: cada caso cambia entre 2 y 4
      flips: { min: 1, max: 5, each: 3 }  # enumerado: 3 casos con 1, 3 con 2, … 3 con 5
```

- **Sin `each`, es aleatorio:** corre con `strategy: fuzz`, cuenta contra `max_execs` y se repite desde la semilla. Con un rango, cada caso sortea cuántos caracteres cambia y después dónde.
- **Con `each`, es un recorrido enumerado:** primero `each` casos con `min` caracteres, luego `each` con `min + 1`, hasta `max`. Corre también con `strategy: enumerate`, cuenta contra `max_cases` y cada caso tiene un nombre estable, `flips 3 #2` (3 caracteres, segunda repetición), con el que `replay` lo reconstruye: las posiciones dependen solo de ese nombre, del paso y del campo, no de la semilla. Con `strategy: fuzz`, la fase aleatoria usa además el mismo rango.
- **Límites:** `min` de 1 a `max`, `max` hasta 4096 y `each` de 1 a 100. En un valor corto, dos repeticiones pueden dar el mismo valor: el duplicado se omite. En `use: body`, el caso se guarda como `body flips 3 #2`.

Ningún modo comprueba antes de enviar si el valor cumple el esquema: los valores se envían tal cual, aunque violen `maxLength` u otras restricciones, y eso es intencional.

Una política de longitud se aplica a un solo campo. `length: {reference: 64, max: 256}` genera longitudes entre 0 y 63 o entre 65 y 256. Sin `reference`, Nadir usa `minLength` y `maxLength` si el esquema declara ambos. El máximo de generación es 256 por defecto y se puede configurar hasta 4096. `alpha` y `raw` requieren una referencia o un rango del esquema. Las longitudes cuentan caracteres, no bytes: con `raw`, 64 caracteres pueden ocupar hasta 256 bytes en UTF-8. Los valores siempre son texto Unicode válido, porque viajan dentro de una cadena JSON. Para probar bytes UTF-8 inválidos o JSON mal formado, usa las pruebas de sintaxis. `alphanum` sin bloque `length` conserva la distribución de `alphanumeric`.

**`values`** añade tus propios valores después del catálogo del modo, en el orden en que los escribes. Pueden ser texto, números, `null`, listas u objetos. En el caso guardado se identifican por su posición (`{"kind": "custom", "option": 0}`). Con **`mode: values`** se envía solo tu lista, sin catálogo, y la lista no puede estar vacía.

**Las listas son exactas.** Un mutador que solo trae una lista (`mode: values` o `path`) da exactamente esos casos: la fase aleatoria de `strategy: fuzz` no lo sortea ni edita sus valores. Así, una lista de valores válidos con `expect: {select: response.status, equals: 200}` nunca recibe un valor inventado. Los demás mutadores del mismo campo sí entran en la fase aleatoria.

**Casos de `mode: schema`.** Se generan según lo que declare el esquema del campo:

| Si el esquema declara… | Casos (nombre en el caso guardado → valor enviado) |
|---|---|
| el campo en `required` | `missing_field` → el campo se quita del cuerpo |
| un `type` | `null_value` → `null` (salvo que admita `null`) y un valor de cada tipo que no admite: `wrong_type_string` → `"nadir"`, `wrong_type_number` → `12345`, `wrong_type_boolean` → `true`, `wrong_type_array` → `[]`, `wrong_type_object` → `{}` |
| `minLength` ≥ 1 | `too_short` → `minLength - 1` caracteres |
| `maxLength` | `at_max_length` → justo `maxLength` caracteres (es válido; sirve para detectar errores de "uno de más" en la base de datos) y `over_max_length` → `maxLength + 1` |
| `format` | `bad_format` → `"not-a-valid-<format>"` |
| `enum` | `not_in_enum` → `"nadir-not-in-enum"` (o `987654321` si el `enum` es numérico) |
| `minimum` / `exclusiveMinimum` | `below_minimum` → `minimum - 1`, o el propio límite exclusivo. Sin límite inferior: `negative_one` → `-1` |
| `maximum` / `exclusiveMaximum` | `above_maximum` → `maximum + 1`, o el propio límite exclusivo |
| `type: integer` | `fraction` → `1.5`, `integer_overflow` → `18446744073709551615` |
| `type: number` | `huge_number` → el mayor `f64` |
| `minItems` ≥ 1 / `maxItems` | `empty_array` → `[]` / `over_max_items` → `maxItems + 1` elementos `null` |
| un objeto con `required` | `empty_object` → `{}` |

El esquema se lee siguiendo `properties` (las `$ref` ya vienen resueltas). `allOf`, `oneOf` y `anyOf` no se recorren.

**Regla implícita `schema:rejects-invalid`.** Todos los casos de `mode: schema` salvo `at_max_length` envían un valor que el esquema prohíbe, así que el paso debe **rechazarlo** con un status ≥ 400. Si responde 2xx o 3xx, la regla falla. Funciona igual que `example:<id>`: no hace falta escribirla. Como los hallazgos se agrupan por regla, la salida muestra el primer caso y lista los demás que también fallaron:

```text
step probe_schema, rule schema:rejects-invalid: fail; expected rejection (status >= 400), observed 200
  same rule also failed in: 0010.json (null_value), 0011.json (wrong_type_number), …, 0016.json (over_max_length)
```

Los valores de `values` no llevan esta regla, porque Nadir no sabe si son válidos. Para ellos, escribe tus propias reglas.

## `http`: cabeceras y parámetros de ruta

`use: http` muta cabeceras y parámetros de ruta igual que `use: json` muta el cuerpo. Los campos usan la misma sintaxis que `bind`:

```yaml
cases:
  mutators:
    - use: http
      fields: [header.X-API-Key]          # puede tener bind: el caso base usa la key válida
      mode: raw
      length: {reference: 64, max: 256}
    - use: http
      fields: [path.kid, header.X-Request-Id]
      mode: unconstrained
      values: ["../../etc/passwd"]
    - use: http
      fields: [header.X-API-Key]
      mode: absent                        # el caso se envía sin la cabecera
```

**Modos:** los mismos que en `json` (`edge_cases` por defecto, `unconstrained`, `schema`, `alpha`, `alphanum`, `num` y `raw` con `length`), más dos propios:
- **`values`:** sin catálogo; solo tus `values`.
- **`absent`:** un caso sin la cabecera (o con el segmento de ruta vacío). Sirve, por ejemplo, para comprobar que sin `X-API-Key` la API responde 401.

**Con `bind`:** si el campo tiene `bind`, el caso base envía ese valor y cada caso mutado lo **reemplaza**; la cabecera nunca sale duplicada. Así se prueba "key válida en el caso base, keys alteradas en los casos mutados".

| | `header.*` | `path.*` |
|---|---|---|
| Qué se envía | El valor tal cual. Una cabecera admite ASCII visible, espacio, tabulador y caracteres no ASCII (viajan como bytes UTF-8); no admite caracteres de control ni saltos de línea | El valor codificado como **un segmento**: `../a b` sale como `..%2Fa%20b`. Solo `A-Z a-z 0-9 - . _ ~` van sin codificar |
| `raw` | ASCII imprimible, tabulador y Unicode, sin caracteres de control | Todo el alfabeto `raw`; se codifica al enviar |
| `unconstrained` | Sin `nul_byte`, que no se puede enviar | Catálogo completo (`\u0000` sale como `%00`) |
| `absent` | Quita la cabecera, aunque tenga `bind` | Segmento vacío (`/sign/`) |
| `schema` | Casos del esquema del parámetro en el OpenAPI (`type`, `enum`, `minLength`/`maxLength`, `format`, `minimum`…). Los valores que no son texto se envían como texto (`12345`, `null`). Si el parámetro es obligatorio, incluye `missing_field` (sin la cabecera). El campo tiene que estar declarado como parámetro: `X-API-Key` suele ser un esquema de seguridad (`apiKey`), y ahí `schema` da error | Igual |

- `length` necesita exactamente un campo. Sin `reference`, usa `minLength` y `maxLength` del esquema del parámetro.
- `values` solo admite texto.
- `print` muestra cada parte con sus modos: `X-API-Key: {{raw|absent}}`, `GET /items/{{unconstrained}}`.
- **Límites:** no se pueden enviar `\r`, `\n` ni otros caracteres de control en una cabecera (el cliente HTTP los rechaza), así que la inyección de cabeceras (CRLF) no se puede probar. Los parámetros de query (`?a=b`) todavía no se admiten.

**`headers`** es el nombre anterior y sigue funcionando: `use: headers` con `fields: [Accept-Language]` y `values: ["en", "es"]` equivale a `use: http` con `fields: [header.Accept-Language]` y `mode: values`. No admite `mode` ni `length`. Los casos guardados con `headers` se siguen repitiendo con `replay`.

### El método y `Content-Type`

Dos partes de la petición que no son parámetros también se mutan con `use: http`. Las dos dan casos enumerados y deterministas. Nadir no supone qué status corresponde, porque cada servicio responde distinto: lo dices tú, con un [`expect`](#expect-lo-que-deben-dar-los-casos-de-un-mutador) en el mutador (por ejemplo `equals: 405`).

```yaml
    - use: http
      fields: [method]
      mode: methods            # los métodos válidos que la ruta no declara
      expect: { select: response.status, equals: 405 }
    - use: http
      fields: [header.Content-Type]
      mode: absent             # sin la cabecera
      expect: { select: response.status, equals: 415 }
    - use: http
      fields: [header.Content-Type]
      mode: values             # solo la lista; sin mode, se suma el catálogo edge_cases
      values: [text/plain, application/xml]
```

- **`method`** va en un mutador propio y admite `mode: methods` o `values`.
  - **`methods`:** prueba `GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE` y `OPTIONS`, menos los que el OpenAPI declara en **la misma ruta**. Si existe `GET /keys`, `POST /keys` no se prueba con `GET`.
  - **`values`:** solo los métodos de la lista, con `mode: values` o sin `mode`; a diferencia de los demás campos, no se suma `edge_cases`. Se admiten los mismos siete. Un método inválido (`G3T`, minúsculas) es trabajo de [`malform`](http-raw.md).
  - **Cuerpo:** `GET`, `HEAD`, `DELETE` y `OPTIONS` se envían sin cuerpo.
  - **`print` y el registro:** `print` muestra `{{methods}} /records`, y el caso se guarda con su nombre (`PUT`).
- **`header.Content-Type`** se acepta aunque no sea un parámetro declarado, si la operación tiene cuerpo, porque esa cabecera la pone Nadir.
  - **Qué hace el caso:** con `absent` se envía sin ella; con `values`, con ese valor y una sola vez. El valor de siempre (`application/json`) no se repite como caso.

Cada combinación de campo y valor genera **una variante**. Con `fields: [title]` en modo `edge_cases` y una cabecera con 2 valores obtienes 7 variantes.

## `path`: un caso por línea de un archivo

`use: json` y `use: http` aceptan `path` en lugar de `mode`: un caso enumerado por cada línea del archivo (relativo al YAML) y por cada campo de `fields`, en orden.

```yaml
- use: http
  fields: [header.X-API-Key, path.kid]
  path: ./payloads.txt
- use: json
  fields: [message_hash.hex, message_hash.alg]
  path: ./payloads.txt
```

- **Contenido:** cualquier texto UTF-8, hasta 1 MiB y 4096 caracteres por línea. Las líneas en blanco se envían como valor vacío; se aceptan finales `\r\n`.
- **Según dónde viaja:** en `json` todo se envía, incluidos NUL y controles (van escapados en el JSON); en una ruta, todo se codifica como un segmento (`../etc` → `..%2Fetc`); en una cabecera se omiten las líneas con caracteres de control, que el cliente HTTP no puede enviar.
- **Con `values`:** se envían después de las líneas. `path` no admite `mode` ni `length`.
- **`print`:** `X-API-Key: {{file}}` y la nota `header.X-API-Key, path.kid: file, 12 lines from ./payloads.txt`.
- **Replay:** cada caso guarda su línea y la huella del archivo. Si el archivo cambió, `replay` se niega: `the file of path.kid in step '…' changed since line 3 was saved`.

`path` es la forma general. `use: file` y `use: file_fuzz` (abajo) se mantienen para los experimentos que ya los usan: recorren las líneas en ciclo hasta `repetitions` y solo admiten letras, dígitos y espacios en un campo del cuerpo.

## `use: body`: caracteres aleatorios en el cuerpo JSON

Los demás mutadores producen JSON válido (los caracteres raros van escapados dentro de una cadena). `use: body` rompe el **texto** del cuerpo: en cada caso aleatorio toma el cuerpo que el paso enviaría, ya serializado y con los `bind` aplicados, y le hace de 1 a `edits.max` cambios en posiciones al azar.

```yaml
cases:
  mutators:
    - use: body
      mode: raw            # alpha, alphanum, num, raw, hex o base64url (por defecto raw)
      edits: { max: 4 }    # por defecto 4, hasta 64; o flips: N para solo reemplazos
```

- **Cambios:** insertar de 1 a 4 caracteres, borrar un tramo de hasta 8, reemplazar un carácter o duplicar un tramo de hasta 16.
- **Qué se inserta:** la mitad de las veces un carácter del modo, la otra mitad uno de estructura de JSON (`{ } [ ] : , " \`), que son los que rompen el parser. Con solo letras, casi todos los cambios caerían dentro de una cadena.
- **Todo el texto, no un campo:** las ediciones caen en cualquier parte del JSON, incluidos las llaves y los nombres. Para romper solo un valor (la firma que devolvió el paso anterior, por ejemplo), usa `use: json` con `flips` sobre ese campo.
- **El mensaje HTTP sigue siendo válido:** el cliente recalcula `Content-Length` y mantiene `Content-Type: application/json`. Para romper el HTTP, usa [`http_raw`](http-raw.md).
- **Requisitos:** `strategy: fuzz` (son casos aleatorios: cuentan contra `max_execs` y se repiten desde la semilla) y una operación con cuerpo `application/json`.
- **`print`:** `body: random edits (raw, 1 to 4 per case: insert, delete, replace, duplicate)`. `debug` muestra el cuerpo ya roto.

**Tamaño exacto: `byte_sizes`.** `byte_sizes: [0, 2097152, 2097153]` agrega un caso **enumerado** por tamaño, con el cuerpo de exactamente esos bytes. Sirve para probar el límite de tamaño de un servicio justo en el borde y uno pasado.
- **Más corto:** se rellena con espacios al final; JSON los ignora, así que sigue siendo válido.
- **Más largo:** se corta, en un límite de carácter, y el JSON queda roto, que también es un caso. `0` envía el cuerpo vacío.
- **Límites:** cada tamaño va hasta 64 MiB, sin repetidos. Se guarda como `body size 2097152`, y `print` muestra `body: sizes 0, 2097152, 2097153 bytes`.
- **Sin `strategy: fuzz`:** un `use: body` con solo `byte_sizes`, sin `edits` ni `flips`, no hace ediciones aleatorias y no la exige.

**`body:handled`** es la regla implícita de estos casos: el servicio debe responder **sin 5xx** antes del timeout. Un 4xx es lo esperado, y un 2xx también se acepta, porque a veces el cambio cae dentro de una cadena y el JSON sigue siendo válido. A diferencia de `wire:handled`, cerrar la conexión sin responder falla (`Unresponsive`), porque el mensaje HTTP es válido. Tus oráculos del paso solo juzgan el caso base: un `expect: 200` fallaría casi siempre con un cuerpo roto. Para pedir algo más concreto, como un 413 pasado el límite, el mutador declara [`expect`](#expect-lo-que-deben-dar-los-casos-de-un-mutador), que se juzga además de `body:handled`.

## `expect`: lo que deben dar los casos de un mutador

Tus oráculos juzgan todos los casos del paso, incluido el caso base. Por eso no pueden pedir un resultado que solo corresponde a los casos alterados. Ejemplo: el caso base de `POST /sign/verification` responde 400, pero un método no permitido debe dar 405, y sin `Content-Type` debe dar 415. Un `equals: 405` en `oracles` fallaría con el caso base.

Para eso, los mutadores `json`, `http` y `body` aceptan `expect`, que **juzga solo los casos de ese mutador** en lugar de tus oráculos. El caso base y los casos de los demás mutadores siguen con tus oráculos.

```yaml
cases:
  mutators:
    - use: http
      fields: [method]
      mode: methods
      expect: { select: response.status, equals: 405 }     # http:expect
    - use: body
      byte_sizes: [2097153]
      expect: { select: response.status, equals: 413 }
    - use: json
      fields: [message_hash.alg]
      mode: schema
      expect: refuses                                       # http:refuses
oracles:
  - { id: base, use: assert, select: response.status, expect: { equals: 400 } }
```

- **`expect: refuses`** agrega la regla `http:refuses`: el servicio debe responder con un **4xx**. Falla con:
  - `ServerError` si responde 5xx;
  - `Assertion` con cualquier otro status (un 200 aceptó lo alterado);
  - `Unresponsive` si no responde antes del timeout o cierra la conexión.
- **`expect` con `select`** agrega la regla `http:expect`: una aserción como las de `oracles`, sobre la respuesta de este paso (`response.status`, `response.header.*`, `response.body.*`, `response.text`), con las mismas condiciones (`equals`, `one_of`, `not_equals`, `matches`, `length_equals`, `contains`, `not_contains`, `exists`, `absent`) y `when` opcional. Como en los oráculos, el valor esperado puede ser la salida de un paso anterior o del mismo paso (`equals: "${steps.split.outputs.sent}"`, ver [comparar con otro paso](oracles.md#comparar-con-otro-paso)). Con `kind: security`, un fallo es `Security`; si no, `Assertion`.
- **Qué casos juzga cada uno:**

| Mutador | Juzga |
|---|---|
| `json` | Los casos que generó este mutador sobre sus `fields`: su catálogo, sus `values`, sus líneas o su generador |
| `http` | Lo mismo, sobre sus `fields` (`header.*`, `path.*`, `method`) |
| `body` | Todos sus casos: los tamaños de `byte_sizes`, el recorrido de `flips` con `each` y las ediciones aleatorias. `body:handled` se sigue sumando |

- **Cada mutador tiene su `expect`.** Varios mutadores pueden apuntar al mismo campo con `expect` distintos, o uno con `expect` y otro sin él. Por ejemplo, una lista válida con `equals: 200`, una inválida con `refuses` y el catálogo `edge_cases` sin `expect`, que se juzga con tus oráculos. Cada caso guarda de qué mutador salió (`variant.mutator` en el registro), y solo ese `expect` lo juzga. Si un caso aleatorio cambia campos de varios mutadores, lo juzgan los `expect` de esos mutadores.
- **Registros anteriores:** un caso guardado sin `variant.mutator`, o uno aleatorio de un generador anterior al `4`, se juzga como antes, con el `expect` de cualquier mutador del campo. Esa era la regla cuando se admitía un solo `expect` por campo.
- **Un `body` por paso.** Puedes combinar `byte_sizes` con `flips` o `edits` en una sola declaración. Su `expect` juzga todos los casos del mutador. Para pedir 400 en `byte_sizes: [0, 2097152]` y 413 en `[2097153]`, usa dos pasos sobre la misma operación. Dos declaraciones `use: body` en un mismo paso dan error al validar.
- **En el crash:** `http:expect · verify · method = "PUT"   (was: "POST") · HTTP 500`, y `replay` lo repite con la misma regla.
- **No aplica** a los renombres de claves, que ya tienen `expect_status`, ni a [`examples`](#examples-casos-concretos-con-status-esperado). En los pasos `cli`, `expect` funciona igual sobre el proceso, con las reglas `file:refuses` y `file:expect` (ver [cli.md](cli.md#expect-lo-que-debe-pasar-con-un-archivo-alterado)).

## Corpus de texto por líneas

En `cases.mutators`, `use: file` envía cada línea tal como se leyó. `use: file_fuzz` usa cada línea como punto de partida, conserva el prefijo compatible con el alfabeto elegido y ajusta la longitud con una semilla fija.

```yaml
cases:
  mutators:
    - use: file_fuzz
      fields: [title]
      path: ./validation-corpus.txt
      repetitions: 100
      mode: alphanum
      seed: 7
      length: {reference: 64, max: 256}
```

El archivo UTF-8 se lee desde la carpeta del experimento. Admite letras, dígitos, espacios y tabulaciones. Se preservan las líneas en blanco como cadenas vacías. El archivo puede tener hasta 1 MiB y cada línea hasta 4096 caracteres. Con `file` se omiten `mode`, `seed` y `length`.

Al llegar al final, Nadir vuelve a la primera línea. Cada repetición consume un caso de `max_cases`, además del caso base. Los casos de archivo se ejecutan después de los ejemplos, antes de la fase aleatoria general. `replay` verifica la huella del archivo antes de enviar el caso.

## `examples`: casos concretos con status esperado

Sirven para probar un valor específico y exigir un código HTTP exacto:

```yaml
cases:
  examples:
    - id: reserved-title-rejected
      field: title              # campo del body
      value: "RESERVED"         # cualquier valor JSON
      expect_status: 422        # status exacto esperado en ESTE paso
```

## Nombres de claves y sintaxis JSON

`fields` selecciona valores y `keys` selecciona nombres de propiedades. Con `strategy: fuzz`, un mutador con `keys` y `mode: alpha`, `alphanum`, `num` o `raw` genera el nombre nuevo durante la ejecución. Cada caso de renombrado cambia una sola propiedad y conserva su valor. Los nombres generados tienen entre 4 y 24 caracteres (`length` no se aplica a los renombres) y evitan colisiones con las demás propiedades del objeto. `expect_status` añade una comprobación opcional por caso.

```yaml
cases:
  mutators:
    - use: json
      keys: [message_hash.alg, message_hash.hex]
      mode: alpha
      expect_status: 400
  examples:
    - id: invalid-json
      syntax: trailing_comma
      expect_status: 400
```

Las pruebas de sintaxis usan documentos fijos con `syntax: incomplete_object`, `trailing_comma`, `leading_text` o `trailing_text`. Requieren una operación con cuerpo JSON y un `expect_status` de la familia `4xx`. Las pruebas de sintaxis consumen el presupuesto de `max_cases` y se pueden reproducir con `replay`.

Los renombres generados consumen el presupuesto aleatorio de `max_execs` y se regeneran con la semilla y la iteración guardadas. Para regresiones explícitas, un mutador con `keys`, `rename_to` y `expect_status` sigue generando un caso enumerado por cada pareja de nombres.

Los ejemplos se ejecutan después de las variantes y también consumen `max_cases`. Cada uno añade una regla implícita llamada `example:<id>`, que falla si el status no coincide.
