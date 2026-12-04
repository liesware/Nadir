# Guía: tu primer experimento

Esta guía arma un experimento en tres pasos contra la API de ejemplo del repositorio, para que puedas correr cada paso y ver lo que pasa. Al final explica qué cambiar para probar tu propio servicio.

Antes de empezar, compila y deja `nadir` en el `PATH` desde la raíz del repositorio, como en el [inicio rápido](../README.md#inicio-rápido-demo):

```bash
cargo build && export PATH="$PWD/target/debug:$PATH"
```

## 1. El flujo feliz: que el caso base pase

Crea la carpeta `mi-experimento/` en la raíz del repositorio y, dentro, `experiment.yaml`:

```yaml
version: 1

experiment:
  name: mi-experimento
  max_cases: 20                       # ejecuciones como máximo, incluido el caso base

  target:                             # Nadir arranca la API y la para al terminar
    command: ["python3", "../tests/fixtures/python_api/server.py", "--port", "${target.port}"]
    ready:
      path: /health                   # espera a que esta ruta responda 2xx

  protocols:
    http:
      base_url: http://127.0.0.1:8080
      openapi: ../examples/create-record/openapi.yaml   # relativo a este YAML

  steps:
    - id: login
      protocol: http
      operation_id: login             # el operationId del OpenAPI
      outputs:
        token:                        # guarda el token para los pasos siguientes
          from: response.body.access_token
          when_status: 200
          secret: true                # se muestra como [hidden]
      oracles:
        - use: openapi                # sin 5xx y con un status documentado
        - id: login-succeeds
          use: assert
          setup: true                 # si falla en el caso base, Nadir se detiene
          select: response.status
          expect:
            equals: 200
```

No hace falta escribir el cuerpo del login: Nadir usa el `example` del `requestBody` del OpenAPI. Valida y corre:

```bash
nadir validate mi-experimento/experiment.yaml
```
```bash
nadir run mi-experimento/experiment.yaml
```

```text
experiment 'mi-experimento' is valid (1 steps)
Target ready: pid 548879 at http://127.0.0.1:8080
Endpoints: 1
Enumeration cases: 0
Cases: 1/1
Findings: 0
Stop reason: EnumerationComplete
```

Todavía no hay nada que variar, así que solo corre el caso base. Sale con código `0`.

## 2. Variar un campo

Agrega un segundo paso al final de `steps`. Crea un registro con el token del login y prueba en `title` los valores que el esquema OpenAPI prohíbe:

```yaml
    - id: create
      protocol: http
      operation_id: createRecord
      auth:
        bearer: "${steps.login.outputs.token}"   # Authorization: Bearer <token>
      bind:
        body.reference: "${case.id}"            # un valor único por caso
      cases:
        mutators:
          - use: json
            fields: [title]
            mode: schema                        # valores fuera del esquema de title
      oracles:
        - use: openapi
```

```bash
nadir run mi-experimento/experiment.yaml
```

```text
crash: schema:rejects-invalid · create · body.title = null   (was: "Default Record") · HTTP 201 → mi-experimento/artifacts/crashes/…json
…
step create, rule schema:rejects-invalid: fail; expected rejection (status >= 400), observed 201
  same rule also failed in: 0002.json (null_value), 0003.json (wrong_type_number), …, 0009.json (over_max_length)
change: body.title removed   (was: "Default Record")
case record: mi-experimento/.nadir/runs/<run-id>/cases/0001.json
replay: nadir replay 'mi-experimento/experiment.yaml' --case 'mi-experimento/.nadir/runs/<run-id>/cases/0001.json'
Enumeration cases: 9
Findings: 1
```

Encontraste un error real de la API de ejemplo: acepta (201) un título ausente, `null`, numérico, vacío o demasiado largo, aunque su OpenAPI lo prohíbe. No escribiste esa regla: `mode: schema` agrega sola la regla implícita `schema:rejects-invalid`, que exige un status ≥ 400. Los 8 casos que la hicieron fallar cuentan como **un** hallazgo, porque son la misma regla en el mismo paso. Sale con código `1`.

Cada línea `crash:` apunta al archivo del caso. Para repetir uno después de corregir el servidor, copia la línea `replay:`.

## 3. Una regla de tu negocio

`openapi` y las reglas implícitas no saben qué debe hacer tu servicio. Las reglas de negocio las escribes tú: por ejemplo, "lo que se crea con 201 se puede leer". Agrega un tercer paso:

```yaml
    - id: read_back
      protocol: http
      operation_id: getRecordByReference
      auth:
        bearer: "${steps.login.outputs.token}"
      bind:
        path.reference: "${case.id}"            # el mismo valor que usó create en este caso
      oracles:
        - id: created-is-readable
          use: assert
          when:                                 # solo si create respondió 201
            select: steps.create.response.status
            equals: 201
          select: response.status
          expect:
            equals: 200
```

Esta regla pasa en todos los casos: la API guarda lo que acepta. El hallazgo del paso 2 sigue ahí.

**Siguientes pasos posibles:**
- Más campos o más valores: `fields: [title, metadata.source]`, `mode: edge_cases` o `values: ["../../etc/passwd"]` ([cases.md](cases.md)).
- Un valor concreto con un status exacto: [`cases.examples`](cases.md#examples-casos-concretos-con-status-esperado).
- Casos aleatorios durante un tiempo: [`exploration: { strategy: fuzz, duration_s: 30 }`](experiment.md#exploration-enumeración-o-fuzzing). Con un plazo, el último caso suele quedar cortado y la corrida sale con código `2` aunque no haya hallazgos: mira `Findings:`.
- Ver cada petición: `print: true` o `debug: true` en el paso ([output.md](output.md)).

## Adaptarlo a tu servicio

1. **Decide quién arranca tu API.** Con un bloque [`target`](experiment.md#target-que-nadir-arranque-tu-servicio), Nadir la arranca y la para, y además detecta si se cae con alguna entrada. Sin `target`, arráncala tú antes de `nadir run`. `base_url` tiene que ser una IP de loopback (`127.0.0.1`, no `localhost`); para otros hosts, mira [`remote`](experiment.md#estructura-completa).
2. **Revisa tu OpenAPI.** Cada operación que uses necesita un `operationId` (o selecciónala con `operation_path: "/ruta/{id}.post"`). Con un `example` en cada `requestBody` no tendrás que escribir el cuerpo: si no lo hay, decláralo en el paso con `body_example`. Todos los parámetros de ruta necesitan un `bind` (`path.id: …`).
3. **Autenticación.**
   - **Token bearer:** `auth: { bearer: "${steps.login.outputs.token}" }`. La operación tiene que declarar un esquema `bearerAuth` en `security`.
   - **API key en una cabecera:** con `bind`, desde una variable de entorno, y ocúltala:

     ```yaml
     experiment:
       hidden: [APP_API_KEY]
       steps:
         - id: list
           protocol: http
           operation_id: listItems
           bind:
             header.X-API-Key: "${env.APP_API_KEY}"
     ```
   - **Contraseñas:** siempre como `${env.VAR}` y en `hidden`, nunca escritas en el YAML. Un token que devuelve un paso se oculta con `secret: true` en su `outputs`.
4. **Escribe el flujo feliz primero**, sin `cases`, con `setup: true` en las reglas imprescindibles, y comprueba que el caso base pasa.
5. **Añade reglas que expresen invariantes** de tu negocio: "lo que se acepta (201) debe poder leerse", "lo que se rechaza (4xx) no debe guardarse" ([`record_absent`](oracles.md)), "un usuario sin permisos recibe 403", "la respuesta cumple el esquema" (`openapi_schema`).
6. **Añade `cases.mutators`** en los campos de entrada que quieras atacar, y `cases.examples` para valores concretos con un status esperado.
7. **Ajusta `max_cases`** para que quepan todos los casos: 1 (caso base) + variantes + ejemplos, hasta 1000. Si no caben, el resumen dice `max_cases reached: … raise max_cases`.
8. Cuando aparezca un hallazgo, **corrige el código y usa `nadir replay`** con el JSON del caso: el código de salida pasa de `1` a `0`.

Consejos:

- Usa `${case.id}` en los campos que deban ser únicos (referencias, emails) para que los casos no choquen entre sí.
- Si tu servicio guarda estado entre casos (una base de datos, claves), mira [`workdir` y `restart: each_case`](experiment.md#estado-aislado-workdir-y-restart) para que cada caso empiece desde los mismos archivos.
- Códigos de salida: `1` es un hallazgo confirmado; `2` es configuración, infraestructura o una corrida incompleta (timeouts, una regla `setup` que falló). Un paso que se salta porque el anterior rechazó la entrada a propósito no la vuelve incompleta ([cuando falta una salida](experiment.md#outputs-pasar-datos-entre-pasos)). Ante resultados inconclusos, revisa los timeouts y si el servicio se cayó.

## Ejemplos incluidos

Los tres funcionan con `nadir run examples/<nombre>/experiment.yaml`, sin variables de entorno: cada uno arranca y para su propia API de ejemplo. La variable `NADIR_FIXTURE_MODE` mete errores a propósito en la API para que veas hallazgos.

| Ejemplo | Puerto | Qué muestra | Resultado sin errores | Para ver hallazgos |
|---|---|---|---|---|
| [create-record](../examples/create-record/experiment.yaml) | 8080 | Flujo completo: login, token, mutadores de cabeceras y `json`, `when`, `record_absent`. 7 variantes. | `Findings: 0`, código `0` | `NADIR_FIXTURE_MODE=title_regression` → 1 hallazgo de regla; `error_on_reserved` → 1 hallazgo `ServerError` (500 con el título `RESERVED`); `exit_on_reserved` → hallazgo `process_exit` (más uno de `accepted-create-persists`, porque en ese modo la API tampoco guarda registros) |
| [auth-matrix](../examples/auth-matrix/experiment.yaml) | 8091 | Matriz de permisos con dos usuarios (admin y usuario normal), solo con el caso base. Las contraseñas por defecto son las de la API de ejemplo; si defines `NADIR_ADMIN_PASSWORD` y `NADIR_USER_PASSWORD`, la API y Nadir usan las tuyas. | `Findings: 0`, código `0` | `NADIR_FIXTURE_MODE=auth_matrix_open` → 2 hallazgos |
| [fuzz-probe](../examples/fuzz-probe/experiment.yaml) | 8081 | `strategy: fuzz` durante 5 segundos con `seed: 1`. Primero enumera 19 variantes: el paso `probe` envía 8 valores agresivos (`unconstrained`: byte NUL, cadena de 64 KiB, HTML, comilla SQL, `${}`…) y el paso `probe_schema` usa `mode: schema` más 3 valores propios. Después ejecuta unos mil casos aleatorios. Ambos pasos validan la respuesta con `openapi_schema`. | `Findings: 0`, pero código `2`: el plazo de 5 s corta el último caso (`step probe: deadline_expired`) y la corrida queda inconclusa | `NADIR_FIXTURE_MODE=lenient` → la API deja de validar `/probe` y aparece 1 hallazgo `schema:rejects-invalid` con 7 casos aceptados (código `1`) |

Los ejemplos usan los nombres anteriores de algunas opciones, que siguen siendo válidos: `adapters`/`adapter` equivalen a `protocols`/`protocol`, y `use: headers` con `fields: [Accept-Language]` equivale a `use: http` con `fields: [header.Accept-Language]` y `mode: values`. En tus experimentos, usa los nombres nuevos.
