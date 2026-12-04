# `http_raw` y `malform`: peticiones mal formadas

`protocol: http` prueba la **lógica de tu API** con peticiones HTTP bien formadas. `protocol: http_raw` prueba **la capa HTTP** (el parser del servidor, por ejemplo el de tu framework) con peticiones **mal formadas**: un `Content-Length` falso, líneas que terminan solo en `\n`, cabeceras rotas, peticiones cortadas… Se declara como un paso más, aunque use el mismo endpoint, y en cada caso los pasos se ejecutan una vez y en orden:

```yaml
steps:
  - id: sign
    protocol: http                     # capa de aplicación
    operation_path: "/sign/{kid}.post"
    # …
  - id: raw-layer
    protocol: http_raw                 # capa HTTP, mismo endpoint
    operation_path: "/sign/{kid}.post"
    body_example: { message_hash: { alg: SHA-256, hex: "0c51…6167" } }
    bind:
      path.kid: k1
      header.X-API-Key: "${env.NADIR_APP_API_KEY}"
    cases:
      mutators:
        - use: malform
          mode: catalog                # por defecto
          # only: [short_length, length_and_chunked, bare_lf]
    oracles:
      - { id: base-signs, use: assert, select: response.status, expect: { equals: 200 } }
```

**Un paso `http_raw`:**
- Usa la configuración de `protocols.http` (`base_url`, `openapi`) y arma la petición igual que `http` (`operation_*`, `bind`, `body_example`, `auth`). La escribe byte a byte en un socket TCP (de loopback, o hacia cualquier host con `protocols.http.remote: true`), con `Host`, `Content-Length` y `Connection: close`. Solo `http`: un paso `http_raw` con un `base_url` `https://` da error al validar, hasta que `http_raw` hable TLS. El caso base también va por este socket, así se comprueba que el endpoint responde antes de romperlo.
- Solo admite `use: malform`, con `mode: catalog`, `only` y `sizes`. Otro mutador, `cases.examples` u `outputs` dan error, y `malform` en un paso `http` también.
- Después de enviar, Nadir cierra su lado de escritura. Un servidor que espera bytes que la petición prometió (un `Content-Length` largo, una línea vacía que no llega) recibe así un fin claro y puede responder o cerrar.

**`mode: catalog`:** una lista fija de malformaciones con nombre. Cada una parte de la petición bien formada, cambia **una sola cosa** y genera un caso. `only` elige algunas; sin `only`, se ejecutan todas. El caso guardado lleva el nombre y `replay` reconstruye los mismos bytes. `mode: random` (corrupción aleatoria de bytes) llegará en una fase posterior.

| Zona | Malformaciones |
|---|---|
| Línea de petición | `bad_method` (`P0ST`), `lowercase_method` (`post`), `bad_version` (`HTTP/9.9`), `missing_version`, `double_space` (`POST  /ruta`), `huge_uri` (64 KiB en la query), `nul_in_path`, `cr_in_path` |
| Cabeceras | `crlf_injection` (un `\r` suelto dentro de un valor: `X-Nadir: nadir\rX-Injected: 1`), `bare_lf` (todas las líneas con `\n`), `header_without_colon`, `space_before_colon` (`Host : …`), `folded_header` (valor continuado en la línea siguiente), `many_headers` (10,000), `huge_header` (64 KiB), `missing_host`, `duplicate_host` |
| Cuerpo | `short_length` (`Content-Length` de la mitad), `long_length` (+100), `negative_length` (`-1`), `non_numeric_length`, `conflicting_lengths` (dos `Content-Length` distintos), `length_and_chunked` (`Content-Length` y `Transfer-Encoding: chunked` a la vez), `bad_chunk_size`, `unterminated_chunked`, `trailing_bytes` (bytes de más después del cuerpo) |
| Final | `no_header_terminator` (sin la línea vacía), `truncated_request` (cortada a la mitad de las cabeceras) |

Las malformaciones del cuerpo usan un cuerpo de relleno si la petición no tiene uno.

**Cómo espera la respuesta.** La petición bien formada lleva `Host` primero, sus cabeceras, `Content-Length` si tiene cuerpo y `Connection: close`. El cliente escribe los bytes tal cual al socket y espera la respuesta con la conexión abierta durante la mitad de `timeout_ms`, porque algunos servidores (hyper, por ejemplo) descartan una respuesta pendiente si el cliente cierra su lado de escritura. Si en ese tiempo no llega nada, cierra su lado de escritura: un servidor que esperaba bytes prometidos por la malformación (un `Content-Length` largo, una línea vacía que falta) ve el final de la petición y puede responder o cerrar. Solo un servidor que no hace ninguna de las dos cosas antes del `timeout_ms` completo cuenta como `Unresponsive`. Si el servidor responde y cierra antes de leerlo todo (un 431 por cabeceras enormes), la escritura falla pero la respuesta se lee igual.

El lector salta las respuestas provisionales `1xx`, acepta `\n\n` como fin de las cabeceras y limita la captura a 64 KiB de cabeceras y 256 KiB de cuerpo. Una respuesta cuyo cuerpo se corta, vence o supera el límite deja el caso inconcluso. Nadir omite sus outputs y oráculos y conserva el diagnóstico. Una corrida inconclusa devuelve código `2` salvo que contenga otro hallazgo confirmado.

**`wire:handled`** es la regla implícita de cada caso mal formado. Tus oráculos del paso se evalúan solo en el caso base (en los casos mal formados quedan `skipped`):

| El servidor… | Veredicto |
|---|---|
| responde 4xx | correcto |
| cierra o reinicia la conexión sin responder | correcto (no marca el caso como incompleto) |
| responde 2xx/3xx | correcto, con el status registrado: HTTP/1.1 permite tolerar algunas formas (líneas solo con `\n`, bytes de más como una segunda petición) |
| responde 5xx | **hallazgo** `ServerError` |
| no responde ni cierra antes de `timeout_ms` | **hallazgo** `Unresponsive` |
| se cae | **hallazgo** `process_exit` |

En la pantalla, `print` muestra la petición base y `malform: catalog, 28 cases`. `debug` muestra los bytes exactos que se enviaron: una fila por cada `\r\n`, con un `\r` o `\n` suelto y los caracteres invisibles escapados. Un crash aparece como `wire:handled · raw-layer · length_and_chunked · HTTP 500`.

**`sizes`: apuntar al límite del servidor.** `huge_uri`, `huge_header` y `many_headers` usan por defecto tamaños muy por encima de cualquier límite: un destino de 64 KiB, una cabecera de 64 KiB y 10 000 cabeceras. Con `sizes` se ajustan, por ejemplo a un byte por encima del límite documentado del servidor, que es donde suelen estar los errores:

```yaml
- use: malform
  only: [huge_uri, huge_header, many_headers]
  sizes:
    uri: 8193        # bytes totales del destino (ruta y query) de huge_uri
    header: 16385    # bytes del valor de X-Nadir en huge_header
    headers: 101     # cabeceras que agrega many_headers
```

Cada valor va de 1 a 16 MiB, y los que no se declaran conservan su valor por defecto. `print` los muestra (`malform sizes: uri 8193 bytes, header 16385 bytes, 101 headers`) cuando difieren de los de siempre.
