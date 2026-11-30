# Arquitectura del código

```text
src/
├── cli/            argumentos (clap) y despacho de validate / run / replay
├── config/         tipos YAML crudos, validación estática, carga + huellas SHA-256
├── experiment/     resolución contra OpenAPI, selectores y referencias ${...}
├── adapters/http/  contrato OpenAPI, construcción de peticiones, transporte HTTP
├── adapters/http_raw/ peticiones byte a byte por socket TCP, catálogo `malform`, lector de respuestas tolerante
├── execution/      WorkflowRunner: ejecuta los pasos, resuelve referencias, extrae outputs
├── mutation/       VariantGenerator: catálogos edge_cases / unconstrained / schema / http (cabeceras y ruta); fuzz.rs: casos aleatorios por semilla
├── exploration/    enumeración, fase aleatoria (fuzz.rs) y presupuesto (libafl/: base del futuro fuzzing con cobertura)
├── evaluation/     oráculos (openapi, openapi_schema, assert, record_absent)
├── finding/        agrupación (deduplicación) de hallazgos
├── storage/        escritura de .nadir/runs/<id>/
├── artifacts/      formato de los registros de caso y del plan de regresión
├── replay/         reconstrucción y re-ejecución de un caso guardado
├── reporting/      salida en la terminal
└── target/         arranque, espera de disponibilidad, vigilancia y parada del servicio (bloque target)
```

Flujo interno: `cli` → `config::load_resolved` (YAML + OpenAPI → `Experiment`) → `WorkflowRunner::from_resolved` → `target::launch` (si hay bloque `target`) → `exploration::run_enumeration` (caso base → `VariantGenerator::enumerate` → variantes → `EvaluatedCase`) → `storage` → `reporting`.

## Decisiones de diseño

El código no lleva comentarios ([PRINCIPLES.md](../internal/PRINCIPLES.md)): la intención está en los nombres y los tipos, el comportamiento esperado en las pruebas, y las decisiones y los contratos aquí.

**Configuración y modelo**
- `config::load` es la única entrada: lee el YAML, lo deserializa rechazando campos desconocidos (`deny_unknown_fields` en todos los tipos crudos) y aplica la validación estática. Nadie fuera de `config` ve `serde_yaml`. Exponer `RawExperiment` y validar después se descartó: dejaría a cada llamador la responsabilidad de no olvidarse de validar.
- `Experiment` es un tipo distinto de `RawExperiment`. La resolución ocurre una vez y produce un modelo inmutable y validado; los tipos crudos no salen de `config`.
- Los modos de los mutadores viven en un solo lugar por decisión: la tabla de nombres válidos por mutador en `config/modes.rs`, la traducción del nombre a `ValueMode` en `resolve::value_mode`, y la generación de texto en `mutation::text` (`Alphabet` y `TextGenerator` con su política de longitud: límites, alrededor del valor base, corta o `flips`). Agregar un alfabeto o un modo toca esos tres archivos y funciona en todos los mutadores.
- Las referencias `${…}` se leen con un analizador escrito a mano: la gramática es trivial y una gramática PEG agregaría una dependencia de compilación. Un texto que es exactamente una referencia es una `Reference`; uno que la contiene, un `Composite`.

**Adaptadores**
- `http`: `contract` resuelve todos los `$ref` de una vez en un árbol en memoria (con detección de ciclos y sin referencias de red) y expone `ResolvedContract`/`ResolvedOperation`; resolver al primer acceso se descartó porque repartiría el manejo de `$ref` por el código. `transport` envuelve `ureq` y es el único que lo ve; garantiza el destino según `check_destination` (loopback, o cualquier host con `protocols.http.remote: true`; es la única función que decide adónde puede ir Nadir), sin redirecciones, timeout en cada petición y cuerpos de respuesta cortados a 256 KiB. `request` aplica primero los `bind` y después los reemplazos del caso.
- `http_raw`: construye la petición igual que `http`, la escribe byte a byte y la rompe con `malform`; cada malformación cambia una sola cosa de la misma petición, con un nombre estable que `replay` reconstruye.
- `cli`: lanza el proceso con exactamente el entorno del paso, `stdin` cerrado, `stdout` y `stderr` leídos en paralelo con un límite de 64 KiB cada uno y el timeout aplicado matando el proceso. Un valor de entorno que no es UTF-8 viaja dentro de Nadir como texto que empieza con NUL (`"\0bytes:"` y los bytes en hex): ningún valor real puede contener NUL, así que no choca con ninguno, y el adaptador lo decodifica al lanzar el proceso.
- `inspect` renderiza sin tocar la terminal, para poder probarlo y reutilizarlo en la pantalla interactiva y en la salida de texto. Primero oculta los secretos y después escapa; el escape solo cambia lo que se muestra, nunca lo que se envía.

**Ejecución y evaluación**
- `WorkflowRunner` guarda los recursos de toda la corrida (protocolos y monitor del proceso); cada caso crea un `CaseContext` nuevo, así que los outputs de un caso nunca pasan a otro.
- Cada oráculo es una función `evaluate_*` que devuelve un `Verdict`: no hay errores de oráculo, solo `inconclusive`.
- `RunBudget` es la única autoridad sobre el tiempo y los contadores: ningún otro módulo consulta el reloj para el presupuesto.
- La deduplicación de hallazgos es una función pura de su `GroupingKey`, sin estado global.
- `replay` reutiliza `WorkflowRunner`: no duplica la ejecución de pasos, y los outputs dinámicos y los secretos se vuelven a obtener en vez de tomarse del registro.
- `ManagedTarget` encapsula el proceso del `target`: lo lanza con el entorno de Nadir más `target.env`, guarda los últimos 64 KiB de stderr, sondea la disponibilidad con una petición HTTP/1.0 mínima y lo detiene con SIGTERM y, a los 2 s, SIGKILL. `ProcessMonitor` permite que una biblioteca aporte su propio monitor para servicios que Nadir no administra.
- `exploration/libafl/` es la base del futuro fuzzing con cobertura y hoy la fase aleatoria no lo usa; de ahí solo sale `CaseSignature`, con el que `finding` agrupa hallazgos.

## Contrato de replay

Un caso guardado no copia los valores que envió: guarda cómo reconstruirlos. Por eso estas cosas no pueden cambiar sin romper los casos ya guardados:

- **Casos aleatorios:** son una función pura de `(experimento, contrato, semilla, iteración)`. El generador de números es SplitMix64, idéntico en todas las plataformas. El orden de las tablas de los alfabetos y la secuencia de sorteos de cada generador son parte del contrato; la prueba `generated_values_stay_stable_for_replay` guarda la huella de los valores generados y falla si cambian.
- **Reglas de generación:** cada caso aleatorio guarda la regla que lo creó (`generator`). Una regla nueva se agrega como versión nueva y las anteriores se conservan sin tocar (la `V1` se usa para los casos guardados antes de `V2`). Agregar una unidad nueva a la regla actual solo es válido si, sin ella, los sorteos no cambian (así se agregó `use: body`).
- **Variantes enumeradas:** se identifican por nombre estable (`wrong_type_number`, `script_tag`, `line 7`), no por posición. Los nombres antiguos (`use: headers` por posición) se siguen resolviendo.
- **Archivos de valores:** una línea de `path` y un campo de archivo `cli` guardan el SHA-256 de su archivo; si el archivo cambió, `replay` se niega en vez de reconstruir otro valor.
- **Recorridos de `flips`:** un caso `flips N #R` toma sus posiciones de `Rng::for_case(semilla, (N << 16) | R)`, donde la semilla es el FNV-1a de 64 bits de `paso/selector` (`paso/VARIABLE` en `envar`, `paso/body` en `body`). Ni la clave ni la fórmula pueden cambiar. Un rango sin `each` solo sortea la cantidad cuando `min < max`, así que `flips: N` genera lo mismo que antes de existir los rangos.
- **Orden estable:** las variables de la forma de mapa de `envar` se ordenan por nombre; las ediciones de `use: body` sortean sus posiciones antes de conocer el texto y las reducen módulo su largo al aplicarlas; recortar un valor de ruta a `max_path_chars` no consume sorteos.
- **Registros:** cada registro lleva `artifact_version`; los campos nuevos son opcionales al leer, para que los registros viejos se sigan cargando, y una versión desconocida se rechaza.

Ejecuta la misma suite que GitHub Actions con `cargo +1.100.0 test --locked`.
Instala esa versión con `rustup toolchain install 1.100.0 --profile minimal`.
Las pruebas de integración requieren `python3` y permiso para abrir sockets
locales (loopback).
