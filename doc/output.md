# Pantalla, resultados y reproducción

## `print` y `debug`: ver las peticiones

Dos campos opcionales de cada paso muestran qué envía Nadir, sin frenar la ejecución: los casos corren a la velocidad normal. Las dos salidas aparecen en la pantalla de `nadir run`, entre los contadores y `Stop reason`.

```yaml
steps:
  - id: sign
    print: true          # muestra una vez la plantilla de la petición
    debug: true          # muestra una petición con su respuesta; espacio pasa a la que esté en curso
    # debug: {auto: 10}  # o cambia sola cada 10 segundos
```

**`print: true`** muestra la petición en formato HTTP. Cada parte que se muta aparece como `{{modo}}` (`{{raw}}`, `{{alphanum}}`, `{{schema}}`, `{{headers}}`, `{{file}}`…). Las referencias aparecen con su nombre (`{{env.API_KEY}}`, `{{case.id}}`, `{{steps.login.outputs.token}}`), sin el valor por defecto de `${env.NOMBRE:-valor}`, que puede ser un secreto, y el largo como `{{len}}`. Debajo hay una línea por mutador y por ejemplo que explica cada marcador:

```
── print: sign ──────────────────────────────────
POST /sign/k1 HTTP/1.1
Host: 127.0.0.1:3000
X-API-Key: {{env.NADIR_APP_API_KEY}}
Content-Type: application/json
Content-Length: {{len}}

{"message_hash":{"{{raw}}":"SHA-256","{{raw}}":"{{raw}}"}}
  message_hash.hex: raw, length 0-63 or 65-256
  keys message_hash.alg, message_hash.hex: raw, one rename per case, expect 400
```

La plantilla junta todas las mutaciones, pero cada caso cambia solo una parte. Por ejemplo, un renombre cambia una sola clave.

**`debug`** muestra una petición real tal como se envió, con su `Content-Length` real y, debajo, **la respuesta a esa misma petición**. La pantalla se queda con esa petición mientras los casos siguen corriendo. Al presionar espacio (o cada N segundos con `auto`), cambia a la petición que esté en curso en ese momento:

```
── debug: sign · case 4512/10001 ────────────────
POST /sign/k1 HTTP/1.1
Host: 127.0.0.1:3000
X-API-Key: [hidden]
Content-Type: application/json
Content-Length: 87

{"message_hash":{"alg":"SHA-256","hex":"7f\u0000é<\u{202E}…"}}

response: 400 {"error":"message_hash.hex must contain only hexadecimal characters"}
[space] refresh · [q] quit          (con auto: refresh in 7 s · [space] now · [q] quit)
```

| Tecla | Qué hace |
|---|---|
| espacio | muestra la petición en curso y su respuesta (con `auto`, además reinicia la cuenta atrás) |
| `q`, `Esc` o Ctrl+C | termina: la petición siguiente no se envía y la ejecución acaba con el resumen normal y `Stop reason: StoppedByUser`. Si se presiona antes de enviar el caso base, no hay nada que guardar y sale con código `2` |

- **Secretos:** se muestran como `[hidden]` solo los valores declarados en [`hidden`](experiment.md#hidden-qué-se-oculta) y los outputs `secret: true`.
- **Caracteres invisibles:** los de control, los de ancho cero, los bidireccionales (`\u{202E}`), el BOM, los separadores de línea y los no-caracteres se muestran escapados como `\u{XXXX}`, pero se envían tal cual.
- **Cuerpos largos:** se cortan en pantalla e indican cuántos bytes faltan. Si la terminal es baja, se ocultan filas; la respuesta, las teclas y la lista de crashes siempre quedan visibles.
- **Sin terminal** (CI, `> archivo`): `print` se escribe una vez. `debug: true` escribe la primera petición con su respuesta; `debug: {auto: N}` escribe una cada N segundos.
- **Alcance:** solo se muestran peticiones de los pasos que tienen `debug`. `nadir replay` ignora los dos campos.
- `auto` va de 1 a 3600 segundos. `debug: false` equivale a no ponerlo.

## Resultados y reproducción

Cada `nadir run` crea una carpeta junto al YAML del experimento:

```text
.nadir/runs/<fecha>-<id>/
├── run.json          # resumen: huellas del experimento y del OpenAPI, caso base, hallazgos, motivo de parada
└── cases/
    ├── 0000.json     # caso base
    ├── 0001.json     # variante 1
    └── ...
```

**Corridas completas.** Mientras corre, la evidencia se escribe en `.nadir/runs/.pending-<id>`, y al terminar la carpeta se renombra a su nombre definitivo. Si ves una carpeta `.pending-…`, esa corrida se interrumpió: puede tener evidencia parcial. Para procesar resultados (en CI, por ejemplo), lee solo las carpetas con nombre definitivo y su `run.json`. Si Nadir no puede escribir, sale con código `2` y dice la ruta pendiente.

**Servicio que no quedó listo.** Si vence el plazo de `service.ready` (o de `target.ready`), Nadir muestra la última causa observada y el paso la guarda en `readiness_failure`: `kind: http_status` con el `status` recibido, o `kind: transport` con el `reason` (`tls_failed`, `connection_failed`, `timeout`).

Cada `cases/NNNN.json` contiene, por paso, el status, el resultado (`completed` o un error de transporte) y el veredicto de cada oráculo. Si una regla falla, también incluye `expected` y `observed`. Al final está el `regression_plan`, que identifica la variante (paso, selector y qué valor del catálogo) sin copiar el valor enviado:

```json
"regression_plan": {
  "experiment_sha256": "0cf7…",
  "openapi_fingerprints": { "openapi.yaml": "49c9…" },
  "variant": {
    "step_id": "get_template",
    "selector": "header.Accept-Language",
    "variant_id": { "kind": "header", "option": 1 },
    "mutator": 0
  }
}
```

`mutator` es la posición del mutador en `cases.mutators` del paso (desde 0). Con él, `replay` reconstruye el caso con ese mutador, y solo su `expect` lo juzga. Los demás campos del registro (versión, huellas de los archivos) se describen en [Arquitectura: versiones de los registros](architecture.md#versiones-de-los-registros).

En `run.json`, `counters.cases_executed` incluye el caso base, los casos inconclusos y los casos aleatorios cuyo registro se descartó. Si detienes la corrida desde `debug`, el caso interrumpido cuenta si ya se intentó alguna operación. `counters.requests_sent` cuenta un intento por petición HTTP o `http_raw` y por lanzamiento CLI, incluidos los fallos de conexión o lanzamiento. Los rechazos previos al envío, los pasos omitidos y las sondas de disponibilidad quedan fuera.

`counters.cases_saved` cuenta los archivos escritos en `cases/`, incluido el caso base si se guardó. El resumen muestra `Cases saved:` cuando ese número difiere de `Cases:`. Si detienes el caso base después del primer intento, queda una corrida inconclusa con contadores y sin registros de caso.

**`Duration:`** mide la ejecución activa desde el inicio del arranque del target, o desde el inicio de la corrida si no se declara un target. Mientras corre aparece debajo de `Findings:` en segundos enteros y se actualiza con cada caso. Al final queda con un decimal, por ejemplo `Duration: 55.3s`.

**Fase aleatoria en `run.json`.** Con `strategy: fuzz`, `"fuzz"` resume la fase aleatoria: `seed`, `executed`, `kept`, `incomplete`, `responses` (por paso, cuántos casos terminaron en cada status o resultado, contando cada copia de un paso concurrente), `signatures`, `corpus`, `derived` y `unsaved_signatures` (firmas que no entraron porque el corpus estaba lleno). [Retroalimentación por firmas](experiment.md#exploration-enumeración-o-fuzzing).

**Motivos de parada** (`Stop reason`):

| Motivo | Qué pasó |
|---|---|
| `EnumerationComplete` | Se ejecutó todo. |
| `MaxCasesReached` | Se acabó `max_cases`. |
| `DeadlineExpired` / `MaxExecsReached` | Con `fuzz`: se acabó `duration_s` o `max_execs`. No es un error, pero si el plazo cortó un caso, la corrida queda inconclusa y sale con `2` cuando no hay hallazgos. |
| `SetupCheckFailed` | Falló una regla `setup` en el caso base (código `2`). |
| `BaselineIncomplete` | El caso base no obtuvo respuesta en algún paso (código `2`). |
| `ProcessExit` | El servicio arrancado con `target` se cayó. Queda un hallazgo con `"kind": "process_exit"`, `exit_code` y `signal` en `run.json`. |
| `StoppedByUser` | Se presionó `q` en `debug`. No es un error y lo ya ejecutado se guarda. |
| `TargetRestartFailed` | Con `restart: each_case`, el servicio no volvió a quedar listo antes de un caso. Sale con código `2` y guarda los casos anteriores. |

### `artifacts/crashes/`: cada crash en cuanto ocurre

Un **crash** es un caso que hace fallar un oráculo (un 500, un status no documentado, una regla tuya, `example:<id>`, `schema:rejects-invalid`…) o que tumba el servicio (`process_exit`). El nombre es el de la carpeta: un caso con un título equivocado y status 200 también es un *crash*, aunque el servicio siga en pie. Varios crashes de la misma regla y el mismo paso cuentan como un solo hallazgo en `Findings:`. En el momento en que ocurre:

1. `Findings:` sube en la pantalla.
2. Nadir escribe el caso en `artifacts/crashes/DD-MM-YYYY-HHMMSS-xxxxxx.json` (hora local y 6 hex aleatorios), dentro de la **carpeta del YAML del experimento**, sin importar desde dónde se ejecute `nadir`.
3. Debajo de `print` y `debug` aparece una línea con la regla, el paso, el status y la ruta:

```
── crashes ─────────────────────────────────────
openapi · sign · HTTP 500 → ./artifacts/crashes/27-11-2026-184512-a3f9c1.json
process_exit · sign → ./artifacts/crashes/27-11-2026-184530-0b7e44.json
```

- **Formato:** el archivo es un registro de caso completo, igual que `cases/NNNN.json`, con los valores declarados en `hidden` y los outputs `secret: true` como `[hidden]`. Se repite con `nadir replay experimento.yaml --case artifacts/crashes/….json`.
- **Qué cambió:** cada registro lleva `changes`, una línea por cosa que el caso cambió, con el valor nuevo y el original cuando se conoce: `config.json:limit = -1   (was: 5)`, `header.X-Key = "k"`, `APP_MODE unset   (was: "dev")`, `key title renamed to TITLE`, `body: 3 random edits`, `malform bare_lf`. Los valores de `hidden` salen como `[hidden]` y un valor largo se corta a 120 caracteres. El resumen muestra esas líneas como `change: …` antes de `case record:`, y `replay` las vuelve a mostrar con lo que envió al repetir el caso.
- **Línea del crash:** regla · paso · caso · resultado. El caso es su nombre cuando lo tiene (`config.json:limit=negative_one`, `VAR=flips 3 #2`, `bare_lf`) o, si no, lo que cambió, hasta 100 caracteres (el detalle completo está en `changes`): `openapi · preview · body.title = "RESERVED"   (was: "x") · HTTP 500`, o `file:handled · app · random case (seed 4, iteration 12): config.json:limit = -1   (was: 5) · exited 101` en un caso aleatorio.
- **Límites.** Los casos de la fase aleatoria comparten un presupuesto de 200 registros por corrida. Nadir muestrea hasta cinco casos por regla y uno por combinación de código de salida y señal del target. Todas las repeticiones suman al contador de ocurrencias del hallazgo en `run.json`.
- **Pantalla:** en vivo se ven los últimos 5 crashes; al final, hasta 20. Sin terminal, cada crash se escribe en una línea `crash: …` en cuanto ocurre.
- **Errores:** si el archivo no se puede escribir (permisos, disco lleno), la línea dice `crash file not written: …` y la ejecución sigue.
- **Git:** `.gitignore` ya ignora `**/artifacts/crashes/`.

### Diagnósticos fuera de los oráculos

No todo problema es una regla que falla. Nadir registra aparte dos situaciones:

- **El servicio se cayó (`process_exit`).** Cuando Nadir confirma que el proceso de `target` terminó, cuenta un hallazgo y escribe en `artifacts/crashes/` un JSON de diagnóstico y, con el mismo nombre, un YAML de solo lectura con el paso, el método, la plantilla de ruta y los metadatos del cuerpo. El YAML omite los valores de las cabeceras, la ruta resuelta y el contenido del cuerpo. Para repetir la caída, usa el JSON de `.nadir/runs/<id>/cases/` que tenga el mismo `case_id`.
- **La conexión falló (`transport_error`).** Un timeout, un reset o una conexión cerrada, cuando no se puede confirmar que el servicio murió. No es un hallazgo: la pantalla lo cuenta en `Transport errors:`, aparte de `Findings:`, y `artifacts/transport-errors/` guarda la primera captura de cada combinación de paso, motivo y fase. Si el propio caso acepta ese cierre (por ejemplo, con `wire:handled`), queda solo en el registro del caso.

Antes de arrancar el target, `run` comprueba que puede escribir en esas carpetas, que pueden quedar vacías. Si una corrida se interrumpe mientras escribe un par JSON/YAML, la siguiente borra el par incompleto y conserva los demás.

**Peticiones no enviables (`unsendable`).** Si el cliente HTTP no puede ni armar la petición, por ejemplo con una URL de más de 65 534 bytes (el límite del crate `http`) o una cabecera inválida, el paso termina como `transport_error (unsendable)`: no llegó nada al servicio, así que no es un fallo de conexión y no se guarda en `artifacts/transport-errors/`. Los oráculos de ese paso quedan `inconclusive`. Para que los casos aleatorios no caigan ahí, los valores aleatorios de parámetros de ruta se recortan a `protocols.http.max_path_chars` caracteres (ver [`experiment.md`](experiment.md#estructura-completa)). Un caso enumerado como `huge_uppercase` (65 536 caracteres) en una ruta sí puede ser no enviable.

**`nadir replay`** vuelve a ejecutar la variante guardada contra el servicio *actual*:

- Antes de enviar nada (y antes de arrancar el `target`), comprueba que el caso guardado se puede repetir. Si no se puede, sale con `2` sin arrancar el servicio.
- Exige el **mismo contenido** del YAML del experimento, comprobado por su SHA-256.
- Los casos aleatorios y los de `body` requieren el mismo OpenAPI. Una variante enumerada puede reproducirse con un OpenAPI actualizado si su campo y su valor siguen siendo compatibles; en ese caso muestra `Replay used a changed OpenAPI contract`. La lista completa está en [qué puede cambiar](capabilities.md#6-registros-y-replay).
- Es la forma de confirmar un arreglo: el código de salida pasa de `1` a `0`.

> Añade `.nadir/` a tu `.gitignore` si no quieres versionar la evidencia.
