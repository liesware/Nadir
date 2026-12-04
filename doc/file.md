# `protocol: file`: cambiar archivos del target durante el caso

Un paso `file` escribe archivos en el directorio de trabajo del target (`target.workdir`) **en medio del caso**, mientras el servicio sigue corriendo. Sirve para probar lo que el servicio vuelve a leer sin reiniciarse: una recarga de configuración, una rotación de claves, un archivo de políticas. El paso no juzga nada; el efecto lo juzgan los pasos siguientes con sus oráculos.

```yaml
target:
  command: ["./app", "serve"]
  ready: { path: /healthz/ready }
  workdir:
    copy:
      - { from: config.json, to: config.json }
      - { from: config.sig, to: config.sig }
  restart: each_case                       # obligatorio con pasos file

steps:
  - id: swap-config
    protocol: file
    write:                                 # from: relativo al YAML; to: relativo al workdir del target
      - { from: next.json, to: config.json }
    cases:
      mutators:
        - use: json                        # cambia lo que escribe este paso
          file: config.json
          fields: [permissions.0.status]
          mode: values
          values: [disabled]
        - use: body
          file: config.json
          mode: alphanum
          edits: { max: 3 }

  - id: reload
    protocol: http
    operation_path: "/config/reload.post"
    oracles:
      - { id: no-5xx, use: assert, select: response.status, expect: { one_of: [200, 400] } }
```

- **`write`:** una lista de `{from, to}` con la misma forma que `workdir.copy`. Cada `to` se reemplaza con el contenido de su `from` (o con el contenido mutado, si un mutador cambia ese archivo). Los destinos no pueden repetirse ni salir del directorio (`..`); un destino en una subcarpeta la crea.
- **Requisitos:** el experimento tiene `target.workdir` y `restart: each_case`, para que cada caso empiece de los archivos copiados y lo que escribió un caso no llegue al siguiente.
- **Mutadores:** `json` y `body` con `file: <un destino de write>`, con las mismas opciones que en los pasos `cli` ([cli.md](cli.md#use-json-y-use-body-con-file-mutar-un-archivo-json)). No llevan `expect`: un paso `file` no observa nada. Para pedir algo de los casos mutados, escribe oráculos en los pasos siguientes; corren en todos los casos, incluidos los que cambió el paso `file`.
- **No admite** `bind`, `outputs`, `auth`, `oracles`, `examples`, `concurrent`, `command`, `env`, `workdir` ni `service`.
- **Resultado:** el paso queda como `wrote N files`. Si no puede escribir (el target no corre en un `workdir`, falta un origen), el caso es un error de entrada.
- **`replay`** repite el caso con el mismo archivo mutado, y verifica la huella de cada `from` como fuente de mutación.

**Ejemplo:** el paso `file` reemplaza una configuración firmada por versiones alteradas sin volver a firmarlas, el paso siguiente pide `POST /config/reload` y los oráculos de después comprueban que la política activa no cambió.
