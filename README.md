# Nadir

Nadir busca errores en APIs HTTP locales. Ejecuta un **flujo de trabajo** de varias peticiones (por ejemplo: iniciar sesión → obtener una plantilla → crear un registro → verificarlo), luego repite ese flujo cambiando **un solo campo a la vez** con valores problemáticos, y comprueba en cada repetición unas **reglas** (oráculos) que tú defines. Cada regla que falla queda guardada como evidencia JSON que se puede **reproducir** después para confirmar si el error se corrigió.

Tú describes el flujo en un archivo YAML (el *experimento*), y las operaciones HTTP se toman de la especificación OpenAPI de tu servicio.

**Qué puede probar:** APIs HTTP con cuerpos JSON (`protocol: http`), el parser HTTP con peticiones mal formadas (`http_raw`), comandos y servicios locales con sus variables de entorno y archivos de configuración (`cli`), y recargas de archivos en caliente (`file`). Prueba valores de catálogos fijos, valores derivados del esquema OpenAPI y tus propios valores, y con `strategy: fuzz` añade casos aleatorios reproducibles. Lo que todavía no hace está en [Limitaciones](doc/limitations.md).

---

## Índice

En esta página:

1. [Inicio rápido (demo)](#inicio-rápido-demo)
2. [Por dónde seguir](#por-dónde-seguir)
3. [Conceptos](#conceptos)
4. [Cómo funciona](#cómo-funciona)
5. [Comandos y códigos de salida](#comandos-y-códigos-de-salida)

---

## Inicio rápido (demo)

Requisitos: Linux, Rust estable con Cargo, Python 3.9 o superior y los puertos locales 8080, 8081 y 8091 libres. Ejecuta los comandos desde la raíz del repositorio. No hace falta definir ninguna variable de entorno.

Compila y deja `nadir` en el `PATH` de esta terminal, para que los comandos de la documentación funcionen tal cual:

```bash
cargo build
```
```bash
export PATH="$PWD/target/debug:$PATH"
```
```bash
nadir run examples/create-record/experiment.yaml
```

El bloque [`target`](doc/experiment.md#target-que-nadir-arranque-tu-servicio) del experimento hace que Nadir arranque la API de ejemplo ([tests/fixtures/python_api/server.py](tests/fixtures/python_api/server.py)), espere a que responda en `/health`, ejecute [el experimento create-record](examples/create-record/experiment.yaml) y pare la API al terminar. Salida esperada (el pid, la duración y el identificador de la corrida cambian):

```text
Target ready: pid 12844 at http://127.0.0.1:8080
Endpoints: 4
Enumeration cases: 7
Cases: 8/8
Findings: 0
Duration: 0.2s
Stop reason: EnumerationComplete
Run record: examples/create-record/.nadir/runs/<run-id>/run.json
```

`Enumeration cases: 7` cuenta las variantes: 2 valores de cabecera (`en`, `es`) más 5 valores *edge cases* para `title`. `Cases: 8/8` suma el caso base. `Findings: 0` significa que ninguna regla falló, y el código de salida es `0`.

Ahora activa un error a propósito en el servidor (la plantilla devuelve un título distinto cuando `Accept-Language: es`):

```bash
NADIR_FIXTURE_MODE=title_regression nadir run examples/create-record/experiment.yaml
```

```text
crash: template-title-preserved · get_template · header.Accept-Language = "es" · HTTP 200 → examples/create-record/artifacts/crashes/<fecha>-<id>.json
step get_template, rule template-title-preserved: fail; expected "Invoice Template", observed "Invoice Template (draft)"
change: header.Accept-Language = "es"
case record: examples/create-record/.nadir/runs/<run-id>/cases/0002.json
replay: nadir replay 'examples/create-record/experiment.yaml' --case 'examples/create-record/.nadir/runs/<run-id>/cases/0002.json'
…
Findings: 1
```

Cómo leerlo: falló la regla `template-title-preserved` del paso `get_template`; el caso que la hizo fallar cambió la cabecera `Accept-Language` a `"es"`. El código de salida es `1`.

Para reproducir ese caso concreto, **copia la línea `replay:` que imprimió Nadir** y ejecútala con y sin el error:

```bash
NADIR_FIXTURE_MODE=title_regression nadir replay 'examples/create-record/experiment.yaml' --case 'examples/create-record/.nadir/runs/<run-id>/cases/0002.json'
```
Sale con `1`: el error sigue.

```bash
nadir replay 'examples/create-record/experiment.yaml' --case 'examples/create-record/.nadir/runs/<run-id>/cases/0002.json'
```
Sale con `0`: corregido.

[`demo.py`](examples/create-record/demo.py) hace lo mismo con opciones más cortas: `python3 examples/create-record/demo.py [--regression] [--case archivo.json]`.

---

## Por dónde seguir

1. **[Guía: tu primer experimento](doc/guide.md).** Un tutorial que puedes copiar y correr contra la API de ejemplo, y luego adaptar a tu servicio. Incluye los demás ejemplos del repositorio.
2. **[El archivo de experimento](doc/experiment.md).** Todas las opciones: `target`, `bind`, `auth`, `outputs`, `hidden`, `max_cases`, fuzzing.
3. **[`cases`: qué variar](doc/cases.md)** y **[`oracles`: qué es un error](doc/oracles.md).** Los dos bloques que escribirás más.
4. **[Pantalla, resultados y reproducción](doc/output.md).** Cómo leer la salida, dónde queda la evidencia y cómo usar `replay`.

Referencia:

| Página | Contenido |
|---|---|
| [Mapa de capacidades](doc/capabilities.md) | Protocolos, mutadores, modos, reglas implícitas y selectores, en tablas |
| [`protocol: cli`](doc/cli.md) | Comandos locales, `env_file`, `workdir`, `service`, mutador `envar` y `mode: spec` |
| [`http_raw` y `malform`](doc/http-raw.md) | Peticiones HTTP mal formadas |
| [`protocol: file`](doc/file.md) | Reemplazar archivos del target en medio del caso, para probar recargas |
| [Limitaciones](doc/limitations.md) | Lo que Nadir todavía no hace |
| [Arquitectura del código](doc/architecture.md) | Para contribuir: módulos, flujo interno y compatibilidad de los registros |

---

## Conceptos

| Término | Qué es |
|---|---|
| **Experimento** | El archivo YAML que describe el flujo, qué variar y qué comprobar. |
| **Paso** (`steps`) | Una petición HTTP, un comando local o una escritura de archivos. Los pasos de un caso se ejecutan en orden. |
| **Caso base** | El flujo completo con los valores normales. Tiene que pasar para que las variantes tengan sentido. |
| **Caso** o **variante** | El flujo completo otra vez, con un cambio. Cada caso se guarda en `cases/NNNN.json`. |
| **Mutador** (`cases.mutators`) | Qué parte de la petición cambia y con qué valores (su **modo**: `edge_cases`, `schema`, `raw`…). |
| **Oráculo** o **regla** (`oracles`) | Una comprobación sobre la respuesta: status, esquema, un campo. Algunas reglas son **implícitas**: Nadir las agrega sola según el mutador, como `schema:rejects-invalid`. |
| **Hallazgo** (`Findings`) | Una regla que falló. Los casos que hacen fallar la misma regla en el mismo paso cuentan como un solo hallazgo. En pantalla y en `artifacts/crashes/` cada caso que hace fallar una regla se llama *crash*, aunque el servicio no se haya caído. |
| **Inconcluso** | No hubo respuesta utilizable (timeout, conexión cortada): la regla ni pasa ni falla. |
| **Replay** | Repetir un caso guardado para comprobar si el error sigue. |

---

## Cómo funciona

```mermaid
flowchart TD
    A[experiment.yaml] --> B[1. Validación estática<br/>campos, versión, referencias]
    O[openapi.yaml] --> C
    B --> C[2. Resolución<br/>operaciones OpenAPI y comandos CLI]
    C --> R[Reservar directorio pendiente]
    R --> T{¿bloque target?}
    T -->|sí| S[Arrancar target.command<br/>y esperar a ready.path]
    T -->|no| D
    S --> D[3. Caso base<br/>el flujo con los valores originales]
    D -->|falla una regla setup: true| Z
    D --> E[4. Planificar variantes<br/>contar el catálogo y aplicar max_cases]
    E --> F[5. Ejecutar cada variante<br/>el flujo completo otra vez]
    F --> G[6. Evaluar oráculos de cada paso]
    G -->|el target se cayó| Y[Registrar process_exit]
    Y --> Z[Parar el target si está gestionado]
    G --> Z
    Z --> H[7. Guardar los casos y run.json<br/>y publicar la corrida completa]
```

Paso a paso:

1. **Validación estática.** Se lee el YAML. Cualquier campo desconocido o mal escrito es un error. Se comprueba la versión (`1`), que los `id` de paso no se repitan, que un paso solo haga referencia a pasos *anteriores*, y que no mutes un campo del cuerpo que ya fijaste con `bind`.
2. **Resolución.** Cada paso HTTP indica `operation_id` u `operation_path`. Nadir resuelve el método, la ruta, los parámetros obligatorios, los esquemas de autenticación y el cuerpo JSON de ejemplo. Los pasos CLI declaran su `command`.

   `run` reserva el directorio de resultados. Si el experimento tiene un bloque [`target`](doc/experiment.md#target-que-nadir-arranque-tu-servicio), Nadir arranca tu servicio y espera a que responda. Los pasos HTTP que se ejecutan sin `target` requieren un servicio ya disponible.
3. **Caso base (baseline).** Se ejecutan todos los pasos en orden con los valores normales. Para cada petición:
   - el cuerpo parte de `body_example` si el paso lo declara, o del `example` del `requestBody` en el OpenAPI. Luego se aplican los valores de `bind`;
   - se resuelven las referencias `${...}`: variables de entorno, salidas de pasos anteriores (como un token) y un `${case.id}` único por caso;
   - después de recibir la respuesta se extraen los `outputs` y se evalúan los `oracles`.

   Si una regla marcada con `setup: true` no pasa en el caso base, la ejecución se detiene, porque las variantes no tendrían sentido (por ejemplo, si el login falla).
4. **Planificación de variantes.** Nadir cuenta los valores de cada catálogo y omite los duplicados y los valores iguales al caso base. Cada variante cambia **exactamente un campo de un paso**. El plan conserva las que caben en `max_cases` después del caso base.
5. **Ejecución de variantes.** Cada variante vuelve a ejecutar el flujo **completo** desde el principio, con un `${case.id}` nuevo. Los valores dinámicos, como los tokens, se obtienen otra vez en cada caso. Después se ejecutan los `cases.examples`, si los hay. Si Nadir arrancó el servicio y este muere durante un caso, se registra un hallazgo `process_exit` y la ejecución se detiene. Con `strategy: fuzz`, después sigue una [fase de casos aleatorios](doc/experiment.md#exploration-enumeración-o-fuzzing) hasta agotar `duration_s` o `max_execs`.
6. **Evaluación.** Cada oráculo da un veredicto: `pass`, `fail`, `skipped` (no se cumplió su condición `when`) o `inconclusive` (no hubo respuesta utilizable, por ejemplo por un timeout).
7. **Hallazgos y evidencia.** Los hallazgos repetidos se agrupan por paso, regla y categoría. Tras parar el target gestionado, Nadir guarda los casos y `run.json` en el directorio pendiente y publica la corrida completa con un renombrado. Cada caso guardado incluye su plan de regresión cuando puede reproducirse.

### Medidas de seguridad integradas

- Por defecto se usan IP de **loopback** (`127.0.0.0/8` o `[::1]`). `protocols.http.remote: true` habilita destinos remotos para los pasos HTTP. Las sondas de `target` y `service` requieren una IP de loopback.
- No se siguen redirecciones (se devuelve el 3xx tal cual) y no se usa ningún proxy.
- Los cuerpos de respuesta se truncan a 256 KiB. Un cuerpo truncado produce `inconclusive` en el oráculo `openapi`.
- Solo se oculta lo que declaras: los valores de las variables listadas en [`hidden`](doc/experiment.md#hidden-qué-se-oculta) y los `outputs` con `secret: true` aparecen como `[hidden]` en pantalla, reportes y evidencia. Lo demás se muestra tal cual.

---

## Comandos y códigos de salida

Compila con `cargo build` y usa `target/debug/nadir` (o añade `target/debug` al `PATH`, como en el inicio rápido), o sustituye `nadir` por `cargo run --` desde la raíz. La salida de Nadir está en inglés.

| Comando | Qué hace |
|---|---|
| `nadir validate experiment.yaml` | Valida el YAML y lo resuelve contra el OpenAPI. No hace peticiones de red. |
| `nadir validate --runtime experiment.yaml` | Comprueba también las variables requeridas y la configuración de arranque en el entorno actual. |
| `nadir run experiment.yaml` | Ejecuta el caso base y los casos enumerados que caben en `max_cases`. Con `strategy: fuzz`, añade una fase aleatoria. Si hay bloque `target`, Nadir arranca y detiene el servicio. |
| `nadir replay experiment.yaml --case case.json` | Repite un caso guardado contra el servicio actual, con un `case.id` nuevo. Con bloque `target`, arranca un servicio nuevo para la repetición. |

Si tu experimento usa una variable de entorno sin valor por defecto (`${env.NOMBRE}`), defínela antes de ejecutar (`export NOMBRE=...`). Si falta, la preparación falla con código `2` y el mensaje indica cuál es. Con `${env.NOMBRE:-valor}`, la variable es opcional.

| Código | Significado |
|---|---|
| `0` | La validación fue correcta, o la ejecución terminó con estado `passed`. |
| `1` | Hay al menos un hallazgo: una regla falló o el servicio arrancado por Nadir se cayó. |
| `2` | Error de configuración o de infraestructura (por ejemplo, el `target` no arrancó), ejecución incompleta (timeout, conexión cortada, caso base incompleto) o fallo de una regla `setup`. |

**Con `strategy: fuzz` y `duration_s`, espera a menudo un `2` aunque no haya hallazgos.** Cuando vence el plazo, el caso que estaba en curso se corta y queda inconcluso, y una corrida con un caso inconcluso y sin hallazgos sale con `2`. Pasa con el ejemplo `fuzz-probe`: la salida muestra `step probe: deadline_expired`. Revisa `Findings:` y las líneas de pasos inconclusos antes de tratarlo como un fallo de infraestructura. Más detalles en [`exploration`](doc/experiment.md#exploration-enumeración-o-fuzzing).

En CI, ejecuta `nadir run experiment.yaml` directamente para conservar el código devuelto por Nadir.
