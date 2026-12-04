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

Cada registro lleva `artifact_version`. `replay` acepta las versiones que conoce (los registros viejos se siguen leyendo) y rechaza una desconocida con `unsupported case record version N`.

Nadir reserva `.nadir/runs/.pending-<id>` antes de arrancar el target. Guarda los casos y luego `run.json` en ese directorio. La ruta definitiva aparece de una vez, mediante un renombrado. Si se interrumpe la publicación, cualquier evidencia guardada queda en `.pending-<id>`. Ante un error de escritura Nadir devuelve código `2` e informa de la ruta pendiente cuando conserva evidencia. Para consumir corridas completas, usa los directorios con el nombre definitivo y su `run.json`.

Si vence el plazo de `service.ready` después de un intento fallido, el paso guarda la última causa en `readiness_failure`. Una respuesta fuera de `2xx` guarda `kind: http_status` y `status`. Un fallo de transporte guarda `kind: transport` y `reason`, como `tls_failed`, `connection_failed` o `timeout`. El campo es opcional y `run` y `replay` muestran la causa cuando está disponible. Si vence el plazo de `target.ready`, el error de arranque también incluye la última causa observada.

Los registros de versión 10 incluyen `regression_plan.source_fingerprints`, un mapa de ID de paso a rutas de origen y sus huellas SHA-256. Un caso enumerado de `body` en CLI guarda el origen de `workdir.copy`. Un caso aleatorio guarda las fuentes candidatas de la generación, como los archivos base de JSON y `body` y las listas declaradas con `path`. El mapa queda vacío cuando no hay archivos locales de mutación. Las huellas cubren esas fuentes estáticas. Las respuestas de pasos anteriores y las variables de entorno se obtienen durante el replay.

Los registros con `target.workdir` usan la versión 11. `regression_plan.target_state` conserva la versión del tipo de caso en `case_version` y un mapa de rutas de destino a huellas SHA-256 en `fingerprints`. Para casos de tipo 10, se siguen comprobando también las huellas de las fuentes de mutación. Un registro histórico sin huellas de estado emite un aviso si el target declara archivos de estado. [Estado aislado y archivos del programa](experiment.md#estado-aislado-workdir-y-restart).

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

`mutator` es la posición del mutador en `cases.mutators` del paso (desde 0). Con él, `replay` reconstruye el caso con ese mutador, y solo su `expect` lo juzga. Los registros anteriores no lo tienen y siguen funcionando.

En `run.json`, `counters.cases_executed` incluye el caso base, los casos inconclusos y los casos aleatorios cuyo registro se descartó. Si detienes la corrida desde `debug`, el caso interrumpido cuenta si ya se intentó alguna operación. `counters.requests_sent` cuenta un intento por petición HTTP o `http_raw` y por lanzamiento CLI, incluidos los fallos de conexión o lanzamiento. Los rechazos previos al envío, los pasos omitidos y las sondas de disponibilidad quedan fuera.

`counters.cases_saved` cuenta los archivos escritos en `cases/`, incluido el caso base si se guardó. El resumen muestra `Cases saved:` cuando ese número difiere de `Cases:`. Si detienes el caso base después del primer intento, queda una corrida inconclusa con contadores y sin registros de caso. La ausencia de `cases_saved` identifica registros históricos cuyos totales se calcularon a partir de los casos guardados.

**`Duration:`** mide la ejecución activa desde el inicio del arranque del target, o desde el inicio de la corrida si no se declara un target. Mientras corre aparece debajo de `Findings:` en segundos enteros y se actualiza con cada caso. Al final queda con un decimal, por ejemplo `Duration: 55.3s`.

**Fase aleatoria en `run.json`.** Con `strategy: fuzz`, `"fuzz"` resume la fase aleatoria: `seed`, `executed`, `kept`, `incomplete`, `responses` (por paso, cuántos casos terminaron en cada status o resultado, contando cada copia de un paso concurrente), `signatures`, `corpus`, `derived` y `unsaved_signatures` (firmas que no entraron porque el corpus estaba lleno). Un caso derivado guarda en su `regression_plan.fuzz` el generador `3` y sus valores (`case`, con `origins`: el mutador de cada cambio). Un caso sorteado de ahora guarda el generador `4`. [Retroalimentación por firmas](experiment.md#exploration-enumeración-o-fuzzing).

**Motivos de parada** (`Stop reason`): `EnumerationComplete` (todo ejecutado), `MaxCasesReached` (se acabó `max_cases`), `DeadlineExpired` y `MaxExecsReached` (con `fuzz`: se acabó `duration_s` o `max_execs`; ninguno de los dos cuenta como error), `SetupCheckFailed` (falló una regla `setup` en el caso base), `BaselineIncomplete` (el caso base no obtuvo respuesta en algún paso) `ProcessExit` (el servicio arrancado con `target` se cayó; queda un hallazgo con `"kind": "process_exit"`, `exit_code` y `signal` en `run.json`) y `StoppedByUser` (se presionó `q` en `debug`; no cuenta como error y lo ya ejecutado se guarda) y `TargetRestartFailed` (con `restart: each_case`, el servicio no volvió a quedar listo antes de un caso; sale con código `2` y guarda los casos anteriores).

### `artifacts/crashes/`: cada crash en cuanto ocurre

Un **crash** es un caso que hace fallar un oráculo (un 500, un status no documentado, una regla tuya, `example:<id>`, `schema:rejects-invalid`…) o que tumba el servicio (`process_exit`). En el momento en que ocurre:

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
- **Línea del crash:** cuando la línea no nombraba el caso, ahora dice qué cambió (hasta 100 caracteres; el detalle completo está en `changes`). Un caso aleatorio queda `file:handled · app · random case (seed 4, iteration 12): config.json:limit = -1   (was: 5) · exited 101`, y una regla sin nombre de caso `openapi · preview · body.title = "RESERVED"   (was: "x") · HTTP 500`. Las líneas que ya nombran el caso (`config.json:limit=negative_one`, `VAR=flips 3 #2`, `bare_lf`) no cambian.
- **Límites.** Los casos de la fase aleatoria comparten un presupuesto de 200 registros por corrida. Nadir muestrea hasta cinco casos por regla y uno por combinación de código de salida y señal del target. Todas las repeticiones suman al contador de ocurrencias del hallazgo en `run.json`.
- **Pantalla:** en vivo se ven los últimos 5 crashes; al final, hasta 20. Sin terminal, cada crash se escribe en una línea `crash: …` en cuanto ocurre.
- **Errores:** si el archivo no se puede escribir (permisos, disco lleno), la línea dice `crash file not written: …` y la ejecución sigue.
- **Git:** `.gitignore` ya ignora `**/artifacts/crashes/`.

### Diagnósticos fuera de los oráculos

Cada salida confirmada del objetivo que se conserva como muestra genera un YAML de solo lectura en `artifacts/crashes/`. Los errores de transporte se guardan en `artifacts/transport-errors/`. El YAML comparte nombre base y `case_id` con su registro JSON de diagnóstico. Incluye el paso, el método, la plantilla de ruta y los metadatos disponibles del cuerpo. Omite valores de encabezados, rutas resueltas y contenido del cuerpo.

Para reproducir una caída con muestra, usa el JSON de `.nadir/runs/<id>/cases/` que tenga el mismo `case_id` que el diagnóstico.

Antes de arrancar el target, `run` comprueba la escritura en los directorios de resultados e incidentes. Los directorios de incidentes pueden quedar vacíos. El YAML confirma que su par JSON/YAML se publicó completo. Si se interrumpe una publicación, la siguiente corrida elimina el par parcial y conserva los pares completos y los hallazgos que solo tienen JSON.

Nadir guarda las salidas confirmadas como `process_exit`. Si el proceso sigue activo o no se puede confirmar su salida, el evento se registra como `transport_error`. Nadir guarda la primera captura por paso, motivo y fase de transporte por ejecución. La consola muestra estos eventos en `transport errors`. `Transport errors` cuenta todas las ocurrencias por separado de `Findings`. Un cierre antes de los encabezados que el propio caso acepta permanece en el registro del caso, fuera del contador y de las alertas de transporte. Una salida confirmada conserva su diagnóstico.

**Peticiones no enviables (`unsendable`).** Si el cliente HTTP no puede ni armar la petición, por ejemplo con una URL de más de 65 534 bytes (el límite del crate `http`) o una cabecera inválida, el paso termina como `transport_error (unsendable)`: no llegó nada al servicio, así que no es un fallo de conexión y no se guarda en `artifacts/transport-errors/`. Los oráculos de ese paso quedan `inconclusive`. Para que los casos aleatorios no caigan ahí, los valores aleatorios de parámetros de ruta se recortan a `protocols.http.max_path_chars` caracteres (ver [`experiment.md`](experiment.md#estructura-completa)). Un caso enumerado como `huge_uppercase` (65 536 caracteres) en una ruta sí puede ser no enviable.

**`nadir replay`** vuelve a ejecutar la variante guardada contra el servicio *actual*:

- Antes de enviar nada (y antes de arrancar el `target`), comprueba que el caso guardado se puede repetir. Si no se puede, sale con `2` sin arrancar el servicio.
- Exige el **mismo contenido** del YAML del experimento, comprobado por su SHA-256.
- Los casos aleatorios y los casos `body` HTTP de versión 10 requieren las huellas originales del OpenAPI. Una variante individual puede reproducirse con un contrato actualizado si su selector y su valor siguen siendo compatibles. Cuando una reproducción usa un contrato diferente, muestra `Replay used a changed OpenAPI contract`.
- Los registros de la versión 1 se pueden leer, aunque avisan de que el contrato original no se puede verificar.
- Es la forma de confirmar un arreglo: el código de salida pasa de `1` a `0`.

> Añade `.nadir/` a tu `.gitignore` si no quieres versionar la evidencia.
