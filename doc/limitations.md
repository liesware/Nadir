# Limitaciones

| Función | Estado |
|---|---|
| Fuzzing guiado por cobertura | No disponible: la fase aleatoria se guía por firmas de caja negra (status, veredictos, clase de error), sin información de qué código ejecuta cada caso. |
| Ctrl+C durante una ejecución larga | Fuera del modo interactivo de `debug`, detiene Nadir y sus grupos de procesos sin escribir `run.json`. |
| `target.coverage` (`mmap_file`, `afl_shm`) | `validate`, `run` y `replay` lo rechazan con código `2`. |
| Reinicio automático del `target` tras una caída | Solo con [`restart: each_case`](experiment.md#estado-aislado-workdir-y-restart): el caso siguiente arranca sobre una copia nueva. Sin eso, una caída detiene la ejecución. |
| `nadir run --corpus` | No disponible: el corpus de firmas vive solo durante la corrida. |
| Parámetros de *query string* | No hay selector de entrada para ellos. |
| Cuerpos que no son JSON | Solo se admiten cuerpos JSON. |
| Hosts que no son loopback | Requieren `protocols.http.remote: true`; `target` y `service` siguen siendo locales. |
| Pasos concurrentes | Solo `http`, con hasta 32 copias por paso y 32 en total por grupo. Una carrera puede no repetirse en `replay`. |

El paquete Rust prohíbe el código `unsafe` (`unsafe_code = "forbid"`).
