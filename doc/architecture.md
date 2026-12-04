# Arquitectura del código

```text
src/
├── cli/            argumentos (clap) y despacho de validate / run / replay
├── config/         tipos YAML crudos, validación estática, carga + huellas SHA-256
├── experiment/     resolución común (resolve/), selectores y referencias ${...}
├── adapters/registry.rs  definición de cada protocolo y construcción de sus adaptadores
├── adapters/http/  contrato OpenAPI, resolución de pasos HTTP, oráculos openapi, construcción de peticiones, transporte HTTP
├── adapters/http_raw/ peticiones byte a byte por socket TCP, catálogo `malform`, lector de respuestas tolerante
├── adapters/cli/   resolución y validación de pasos CLI, lanzamiento de procesos, comprobaciones de proceso
├── adapters/file/  pasos `file`: escriben archivos en el workdir del target durante el caso
├── adapters/files/ mutación de archivos compartida por `cli` y `file` (`json` y `body` con `file`)
├── formats/        PayloadFormat: único punto de entrada para codificar y decodificar cuerpos
├── execution/      WorkflowRunner: ejecuta los pasos, resuelve referencias, extrae outputs
├── mutation/       VariantGenerator: catálogos edge_cases / unconstrained / schema / http (cabeceras y ruta); fuzz.rs: casos aleatorios por semilla
├── exploration/    enumeración, fase aleatoria (fuzz.rs), firmas y corpus (signature.rs, corpus.rs) y presupuesto
├── evaluation/     oráculos (openapi, openapi_schema, assert, record_absent)
├── finding/        agrupación (deduplicación) de hallazgos
├── storage/        reserva y publicación de corridas e incidentes
├── artifacts/      formato de los registros de caso y del plan de regresión
├── replay/         reconstrucción y re-ejecución de un caso guardado
├── reporting/      salida en la terminal
└── target/         arranque, espera de disponibilidad, vigilancia y parada del servicio (bloque target)
```

El comando `run` carga el experimento con `config::load_resolved`, prepara `WorkflowRunner` y reserva el directorio pendiente antes de arrancar el target. Tras el caso base, `DeterministicPlan` usa `VariantGenerator::select` para contar las variantes y conservar las que caben en el presupuesto. El plan comparte los descriptores y guarda solo el índice, el valor y la identidad de replay de cada variante seleccionada.

Tras la ejecución se detiene el target gestionado. `storage` escribe los casos y `run.json` y publica el directorio completo con un renombrado. `reporting` muestra las rutas definitivas. [Formato y publicación de resultados](output.md#resultados-y-reproducción).

## Decisiones de diseño

La intención del código se expresa en los nombres y los tipos. Las pruebas muestran el comportamiento esperado y este documento describe los contratos entre módulos.

**Configuración y modelo**
- `config::load` devuelve un `RawExperiment` tras deserializar el YAML y aplicar la validación estática. `config::load_resolved` usa la misma validación, carga el OpenAPI cuando se declara y es la entrada que usa la CLI.
- La resolución transforma los tipos crudos de configuración en un `Experiment`. La configuración resuelta conserva las huellas de los insumos para la comparación durante `replay`.
- Los modos de los mutadores viven en un solo lugar por decisión: la tabla de nombres válidos por mutador en `config/modes.rs`, la traducción del nombre a `ValueMode` en `resolve::value_mode`, y la generación de texto en `mutation::text` (`Alphabet` y `TextGenerator` con su política de longitud: límites, alrededor del valor base, corta o `flips`). Agregar un alfabeto o un modo toca esos tres archivos y funciona en todos los mutadores.
- Las referencias `${…}` se leen con un analizador escrito a mano: la gramática es trivial y una gramática PEG agregaría una dependencia de compilación. Un texto que es exactamente una referencia es una `Reference`; uno que la contiene, un `Composite`.

**Adaptadores**
- `http` usa `contract` para resolver las referencias `$ref` en memoria y exponer `ResolvedContract` y `ResolvedOperation`. `transport` configura los agentes de `ureq` del cliente HTTP y de `ReadyProbe`, aplica `check_destination` y gestiona TLS según `tls_skip_verify`. El cliente limita la captura del cuerpo a 256 KiB. `request` aplica primero los `bind` y después los reemplazos del caso.
- `http_raw`: construye la petición igual que `http`, la escribe byte a byte y la rompe con `malform`; cada malformación cambia una sola cosa de la misma petición, con un nombre estable que `replay` reconstruye.
- `cli`: lanza el proceso con exactamente el entorno del paso, `stdin` cerrado, `stdout` y `stderr` leídos en paralelo con un límite de 64 KiB cada uno y el timeout aplicado matando el proceso. Un valor de entorno que no es UTF-8 viaja dentro de Nadir como texto que empieza con NUL (`"\0bytes:"` y los bytes en hex): ningún valor real puede contener NUL, así que no choca con ninguno, y el adaptador lo decodifica al lanzar el proceso.
- `inspect` renderiza sin tocar la terminal, para poder probarlo y reutilizarlo en la pantalla interactiva y en la salida de texto. Primero oculta los secretos y después escapa; el escape solo cambia lo que se muestra, nunca lo que se envía.

**Ejecución y evaluación**
- `WorkflowRunner` guarda los recursos de toda la corrida (protocolos y monitor del proceso); cada caso crea un `CaseContext` nuevo, así que los outputs de un caso nunca pasan a otro.
- Cada oráculo es una función `evaluate_*` que devuelve un `Verdict`: no hay errores de oráculo, solo `inconclusive`.
- `RunBudget` es la única autoridad sobre el tiempo y los contadores: ningún otro módulo consulta el reloj para el presupuesto.
- La deduplicación de hallazgos es una función pura de su `GroupingKey`, sin estado global.
- `replay` reutiliza `WorkflowRunner`: no duplica la ejecución de pasos, y los outputs dinámicos y los secretos se vuelven a obtener en vez de tomarse del registro.
- `ManagedTarget` lanza el proceso con el entorno de Nadir más `target.env` y guarda los últimos 64 KiB de stderr. Sondea la disponibilidad con `ReadyProbe`, compartido con los pasos CLI que declaran `service.ready`. Si vence el plazo, conserva la última causa observada. Para detener el grupo del target envía SIGTERM y puede esperar hasta dos segundos antes de usar SIGKILL. `ProcessMonitor` permite aportar un monitor para un servicio externo.
- `exploration/signature.rs` define `CaseSignature`, que guía la fase aleatoria. `finding` agrupa hallazgos solo por su `GroupingKey`.
- Los oráculos `openapi` y `openapi_schema` y las comprobaciones implícitas de cada protocolo (`wire:handled`, `body:handled`, `file:refuses`, `startup:refuses`…) viven en su adaptador (`conformance.rs`, `checks.rs`). `evaluation` solo los llama.

## Agregar un protocolo o un formato

Ningún módulo fuera de `src/adapters/` compara nombres de protocolo ni hace `match` sobre `ProtocolKind`, `StepObservation` o `StepTarget`. Validación, resolución común, evaluación, firmas, registros y replay leen propiedades con nombre de la definición del protocolo (`runs_processes`, `uses_openapi`, `tolerates_cut_responses`, `concurrent`…) o métodos de la observación (`status`, `response_label`, `incomplete_label`, `error_payload`).

`tests/architecture.rs` hace cumplir esta frontera: falla si el código de producción fuera de `src/adapters/`, `observation/mod.rs` y `experiment/types.rs` nombra un protocolo, hace `match` sobre esas variantes o lee el destino propio de un protocolo (`step.http()`, `step.cli()`, `step.file()`). Para eso `Step` ofrece métodos neutrales: `operation_key`, `declared_statuses`, `service`, `file_source`. Los módulos de prueba quedan fuera de la comprobación.

**Protocolo.**
1. Crear `src/adapters/<nombre>/` con:
   - el adaptador, que implementa `StepProtocol`;
   - `resolve.rs` con `resolve_step(raw_step, kind, context) -> Step`, que lee su contrato y arma su `StepTarget`;
   - su tipo de observación, con `select` y lo que piden los métodos de `StepObservation`;
   - sus comprobaciones implícitas, si las tiene.
2. Registrarlo. El compilador marca cada lugar, y no hay otros:
   - una variante en `ProtocolKind` y en `StepTarget` (`experiment/types.rs`);
   - su `ProtocolDefinition` en `adapters/registry.rs` y sus brazos en `definition`, `resolve_step` y `open`;
   - una variante en `StepObservation` (`observation/mod.rs`), donde cada método despacha una sola vez;
   - si trae selectores propios (por ejemplo `grpc.code`), sus variantes en `ObservationSelector` y su familia en `observes()`.

Se eligió un conjunto cerrado de enums con un solo lugar de despacho, en vez de plugins abiertos con `dyn`. Así el compilador comprueba que cada protocolo cubra todos los casos, y Nadir no carga protocolos de crates externos.

**Formato.** `PayloadFormat` (`formats/mod.rs`) es el único punto de entrada: `parse`, `name`, `media_type`, `encode`, `decode` y `of_media_type`. Un formato nuevo es `formats/<nombre>.rs`, que codifica y decodifica a un árbol `serde_json::Value`, más una variante. Las respuestas se decodifican según su `Content-Type`; sin uno conocido se leen como JSON, como antes. Siguen siendo de JSON, a propósito: `openapi_schema` (valida con JSON Schema), los ejemplos `syntax` y `process.stdout_json`.

## Contrato de replay

Un caso guardado no copia los valores que envió: guarda cómo reconstruirlos. Por eso estas cosas no pueden cambiar sin romper los casos ya guardados:

- **Casos aleatorios.** Se reconstruyen a partir de la configuración, el contrato, los insumos de mutación, la semilla, la iteración y las opciones del generador guardado. El generador de números es SplitMix64. La prueba `generated_values_stay_stable_for_replay` fija la secuencia de los valores generados.
- **Reglas de generación:** cada caso aleatorio guarda la regla que lo creó (`generator`). Una regla nueva se agrega como versión nueva y las anteriores se conservan sin tocar (la `V1` se usa para los casos guardados antes de `V2`, y la `V2` para los guardados antes de `V3`, número `4`, que deja fuera las listas exactas y guarda el mutador de cada cambio). Agregar una unidad nueva a la regla actual solo es válido si, sin ella, los sorteos no cambian (así se agregó `use: body`).
- **Variantes enumeradas:** se identifican por nombre estable (`wrong_type_number`, `script_tag`, `line 7`, `PUT`), no por posición. Los casos enumerados de `body` (`flips 3 #2`, `size 2097152`) se guardan como `body_case`; los registros que dicen `body_flips`, de antes de existir `byte_sizes`, se siguen leyendo. Los nombres antiguos (`use: headers` por posición) se siguen resolviendo.
- **Archivos de valores.** Una variante de `path` guarda la línea y una huella derivada del SHA-256 del archivo. Una variante de un campo en un archivo CLI también guarda el SHA-256 de ese archivo. Los casos aleatorios y los casos enumerados de `body` de versión 10 verifican `source_fingerprints` ([versiones de los registros](#versiones-de-los-registros)).
- **Recorridos de `flips`:** un caso `flips N #R` toma sus posiciones de `Rng::for_case(semilla, (N << 16) | R)`, donde la semilla es el FNV-1a de 64 bits de `paso/selector` (`paso/VARIABLE` en `envar`, `paso/body` en `body`). Ni la clave ni la fórmula pueden cambiar. Un rango sin `each` solo sortea la cantidad cuando `min < max`, así que `flips: N` genera lo mismo que antes de existir los rangos.
- **`flips` sobre un valor de otro paso:** el caso guarda las ediciones de texto (`TextEdit`, en `mutation::edit`), no el texto: las posiciones salen de la misma clave `paso/selector` y se reducen módulo el largo del valor recibido al enviar. Los campos con un valor conocido de antemano siguen con el `flip` de siempre, para no cambiar los casos ya guardados.
- **`flips` sobre un texto vacío:** cada `Flip` escribe su carácter, así que N cambios dan N caracteres, igual que el `flip` de un campo sin valor. Antes un cuerpo o un valor vacío se enviaba igual, como el caso base; solo esos casos cambian al repetirlos.
- **Orden estable:** las variables de la forma de mapa de `envar` se ordenan por nombre; las ediciones de `use: body` sortean sus posiciones antes de conocer el texto y las reducen módulo su largo al aplicarlas; recortar un valor de ruta a `max_path_chars` no consume sorteos.
- **Registros:** cada registro lleva `artifact_version`; los campos nuevos son opcionales al leer, para que los registros viejos se sigan cargando, y una versión desconocida se rechaza.

## Versiones de los registros

Cada registro de caso lleva `artifact_version`. `replay` acepta las versiones que conoce y rechaza una desconocida con `unsupported case record version N`. El tipo de caso decide la versión y desde dónde se reconstruye:

| Versión | Tipo de caso | Se reconstruye desde |
|---|---|---|
| 1 | Registros antiguos | Su posición en el catálogo (avisa de que no puede verificar el contrato original) |
| 2 | Caso base, variante de un mutador (también `json` con `file`), ejemplo con `field`/`value`, caso aleatorio anterior a la versión 10 | El nombre del valor en el catálogo, el ejemplo, o la semilla y la iteración |
| 3 | `file` / `file_fuzz` | La línea, la iteración y la huella del archivo |
| 4 | Ejemplo que cambia el JSON entero (`syntax`, renombre fijo) | El ejemplo guardado |
| 5 | `malform` | El nombre de la malformación |
| 6 | `envar` | La variable y el caso (`value`, `line`, `spec`, `catalog`, `unset`) |
| 7 | `envfile` sin huella | El nombre del caso; se reproduce con un aviso de base sin verificar y, si el nombre se repite, usa el primer archivo que lo declara |
| 8 | `envfile` | El nombre del caso, el archivo copiado y su huella |
| 9 | Caso enumerado de `body` sin huellas | El tamaño o el número y la repetición del cambio |
| 10 | Caso enumerado de `body` o caso aleatorio | El identificador del caso o la semilla y la iteración, con huellas de las fuentes |
| 11 | Caso con `target.workdir` | La versión del tipo de caso y las huellas de los archivos de estado inicial del target |

- **Huellas de las fuentes (versión 10).** `regression_plan.source_fingerprints` es un mapa de ID de paso a rutas de origen y sus SHA-256. Un caso enumerado de `body` en CLI guarda el origen de `workdir.copy`; un caso aleatorio, las fuentes candidatas de la generación (los archivos base de `json` y `body` y las listas de `path`). El mapa queda vacío si no hay archivos locales de mutación. Las respuestas de pasos anteriores y las variables de entorno se obtienen durante el replay. Los casos de `body` y aleatorios sin huellas se reproducen con un aviso de fuentes sin verificar.
- **Estado del target (versión 11).** `regression_plan.target_state` guarda la versión del tipo de caso en `case_version` y un mapa de rutas de destino a SHA-256 en `fingerprints`. En casos de tipo 10 también se comprueban las huellas de las fuentes. Un registro sin huellas de estado avisa si el target declara archivos de estado.
- **Generadores de casos aleatorios** (`regression_plan.fuzz.generator`). El `4` es el actual: igual al `2`, pero deja fuera las listas exactas y guarda de qué mutador salió cada cambio (`origins`). Un caso derivado del corpus se guarda con el `3` y sus valores. Los casos del `2` se siguen regenerando con el `2`, y los registros sin `generator` usan la regla anterior de 1 a 3 campos.
- **`expect` por mutador.** Un caso sin `variant.mutator`, o uno aleatorio de un generador anterior al `4`, se juzga con el `expect` de cualquier mutador del campo, la regla de cuando se admitía un solo `expect` por campo.
- **Otros campos opcionales.** Un `run.json` sin `counters.cases_saved` es anterior a ese contador: sus totales se calcularon a partir de los casos guardados. Los registros viejos dicen `non_loopback` donde los nuevos dicen `destination_rejected`.

## Pruebas

Ejecuta la misma suite que GitHub Actions con `cargo +1.100.0 test --locked`.
Instala esa versión con `rustup toolchain install 1.100.0 --profile minimal`.
Las pruebas de integración requieren `python3` y permiso para abrir sockets
locales (loopback).
