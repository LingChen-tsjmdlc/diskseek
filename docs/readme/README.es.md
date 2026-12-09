# diskseek

Herramienta independiente de índice y búsqueda de nombres para todo el disco.

[![Version](https://img.shields.io/badge/version-0.1.1-blue.svg)](../../VERSION) [![Rust](https://img.shields.io/badge/rust-2024-orange.svg)](../../Cargo.toml) [![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-green.svg)]

[English](../../README.md) | [中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md) | **Español** | [Français](README.fr.md) | [Deutsch](README.de.md) | [Русский](README.ru.md) | [Português (BR)](README.pt-BR.md)

```powershell
diskseek search --text readme
```

## Características

- **Doble clic y a buscar** — Un único exe en Windows reutiliza o inicia el servicio de índice, y la ventana sigue el tema claro/oscuro del sistema.
- **Resultados mientras escribes** — Resultados paginados, orden por columna, filtro por tipo y menú contextual para abrir o copiar una ruta.
- **Todos los discos en una lista** — Todos los volúmenes configurados comparten un índice; Windows incluye los discos fijos locales por defecto.
- **CLI y scripts incluidos** — Siete acciones: build, serve, search, status, rescan, shutdown y bench, sobre el mismo canal local.
- **Estado honesto** — Progreso con dos decimales, recuento en vivo y modo de colector, motivo de degradación y elevación en `status`.
- **Abierto y compilable** — MIT / Apache-2.0, con la app y la CLI sobre la misma base de código; CLI y servicio cubren Windows, macOS y Linux, la app de escritorio es Windows por ahora.
- **Solo nombres** — Nunca lee el contenido de los archivos; no es búsqueda de texto completo.

## Inicio rápido

En Windows, haz doble clic en `diskseek-ui.exe`. Reutiliza un servicio en
marcha o inicia uno en segundo plano. Puedes escribir mientras se construye el
primer índice; los resultados aparecen al terminar. La ventana sigue el tema
claro/oscuro de Windows sin reiniciar. Cerrar la ventana no detiene el servicio.

Desde la terminal:

```powershell
diskseek build --root C:/
diskseek serve
diskseek search --text readme
```

`build` escribe el primer índice, `serve` lo mantiene al día y responde, y
`search` se conecta al servicio. Si no hay servicio, `search` devuelve
`SERVICE_NOT_RUNNING` en lugar de entregar datos antiguos en silencio.

## Las siete acciones

| Acción     | Qué hace                                     |
| ---------- | -------------------------------------------- |
| `build`    | Recorre las raíces y escribe una instantánea |
| `serve`    | Queda residente, vigila cambios y responde   |
| `search`   | Ejecuta una consulta                         |
| `status`   | Informa estado, progreso, conteo y colector  |
| `rescan`   | Pide una reconciliación                      |
| `shutdown` | Detiene el servicio residente                |
| `bench`    | Cronometra consultas repetidas               |

Hay dos comandos **experimentales** más, solo en Windows: `index-lab` crea o
inspecciona un índice SQLite en disco y `serve-disk-preview` inicia un servicio
aparte que lo usa. Tienen su propio socket y directorio de datos; no sustituyen
al servicio predeterminado.

## Configuración

El archivo por defecto está en `~/.diskseek/config.toml`; `~` es el directorio
personal del usuario actual.

```toml
roots = ["C:/", "D:/"]
excludes = ["**/.git/**", "**/node_modules/**"]
low_priority = true
mft_first = true
native_collector = true
reconcile_interval_secs = 300
```

| Clave                     | Valor por defecto                     | Significado                                          |
| ------------------------- | ------------------------------------- | ---------------------------------------------------- |
| `roots`                   | vacío (Windows: discos fijos locales) | Directorios a indexar                                |
| `excludes`                | `**/.git/**`, `**/node_modules/**`    | Patrones omitidos                                    |
| `snapshot_path`           | `~/.diskseek/index/index.snap`        | Instantánea con ranura A/B                           |
| `socket_path`             | `~/.diskseek/diskseek.sock`           | Canal local entre UI, CLI y servicio                 |
| `service_record_path`     | `~/.diskseek/changes.log`             | Diario de cambios fuera de la instantánea            |
| `state_dir`               | `~/.diskseek/state`                   | Estado de trabajo                                    |
| `reconcile_interval_secs` | `300`                                 | Intervalo de reconciliación en segundo plano         |
| `poll_interval_secs`      | `2`                                   | Intervalo del colector de respaldo                   |
| `low_priority`            | `true`                                | Poner el escaneo en modo de segundo plano de Windows |
| `mft_first`               | `true`                                | Preferir la tabla maestra de archivos NTFS           |
| `native_collector`        | `true`                                | Usar notificaciones nativas del sistema              |
| `index_extra_fields`      | `false`                               | Guardar tamaño y fecha de modificación               |
| `default_limit`           | `100`                                 | Resultados por página                                |

Usa `--config <ruta>` para otro archivo y `--socket <ruta>` para conectarte a un
servicio existente sin iniciar uno.

## Cómo se mantiene al día

El primer escaneo prefiere la **tabla maestra de archivos** de Windows (la lista
de nombres que NTFS ya mantiene). Los atributos se leen por lotes por
directorio y la lectura de directorios es concurrente por niveles. Solo el
volumen que no puede leerse así pasa a recorrer directorios.

Después, cada volumen NTFS tiene su **diario de cambios**. Si el diario sigue
intacto, se reproducen solo los cambios; si se cortó, cambió el disco o hay un
cambio irresoluble, se reescanean solo las raíces de ese volumen. La posición
del diario se guarda en la misma instantánea que el índice. En macOS se usan
eventos del sistema de archivos; en Linux se escuchan los puntos de montaje.
`status` indica el modo real con `collector_mode` y `degraded_reason`.

En Windows el ejecutable pide `highestAvailable`. Con permisos suficientes lee
la tabla maestra; un usuario estándar pasa al recorrido de directorios.
`elevated` en `status` muestra el estado real de permisos.

## Estado y errores

| Campo o código        | Significado                                               |
| --------------------- | --------------------------------------------------------- |
| `state`               | `building`, `catching_up`, `ready`, `degraded` o `failed` |
| `fresh`               | Si el índice alcanzó las notificaciones de cambio         |
| `progress`            | Etapa actual y porcentaje con dos decimales               |
| `file_count`          | Objetos indexados, actualizado desde el índice vivo       |
| `SERVICE_NOT_RUNNING` | No hay servicio residente en el canal                     |
| `INDEX_BUILDING`      | El primer índice aún no está listo                        |
| `NEED_FULL_RESCAN`    | El diario ya no puede garantizar una puesta al día segura |

Más detalle en [Notas de interfaz](../接口说明.md).

## Aplicación de escritorio para Windows

La ventana tiene cuadro de búsqueda, tabla de resultados y barra de estado. La
tabla admite paginación, orden por columna, filtro por tipo (todo / archivos /
carpetas) y menú contextual para abrir o copiar una ruta. El conteo de la barra
de estado se actualiza sin recargar la tabla, así que el desplazamiento y la
selección sobreviven a las actualizaciones del índice.

Para ejecutarla desde el código fuente:

```powershell
cargo run --manifest-path .\ui\Cargo.toml --locked
```

La UI es un crate aparte (`ui/`) que enlaza la misma biblioteca `diskseek` que
la CLI. Depende de `gpui-kit` 0.12.0.

## Compilar desde el código fuente

| Necesario | Versión                                        |
| --------- | ---------------------------------------------- |
| Rust      | edition 2024 (toolchain stable)                |
| Windows   | Herramientas de compilación MSVC para CLI y UI |
| CMake     | Solo para dependencias incluidas en la UI      |

```powershell
cargo build --release --locked
cargo build --release --locked --manifest-path .\ui\Cargo.toml
cargo test --release --locked
```

Las compilaciones sin red y las reglas de dependencias están en
[Guía de compilación y contribución](../构建与贡献.md).

## Rendimiento medido

Compilación release de Windows, misma máquina, `C:` en SSD. El modo por defecto
no molesta al trabajo en primer plano; desactivar `low_priority` va a plena
velocidad.

| Alcance                 | Objetos | Por defecto | `low_priority = false` |
| ----------------------- | ------- | ----------- | ---------------------- |
| Directorio personal `~` | 1,711 M | 53,0 s      | 26,6 s                 |
| `C:/` completo          | 2,450 M | 89,9 s      | 33,4 s                 |

Con `low_priority = true`, la cola media del disco del sistema durante el
escaneo fue 0,17, frente a 0,50 con prioridad normal y 0,00 en reposo. Son
cifras del primer escaneo; con el diario intacto, la puesta al día tras reiniciar
es mucho más corta.

## Estructura del proyecto

```
src/
  core/       JSON, regex, progreso, errores, socket local
  config/     configuración y directorio de datos
  scan/       escaneo, registros de cambio, colectores, grupos por volumen
  index/      índice en memoria, instantánea, índice en disco
  platform/   código específico de Windows / macOS / Linux
  serve/      servicio residente y vista previa del índice en disco
  main.rs     CLI
ui/           aplicación de escritorio para Windows
docs/         guía de compilación y notas de interfaz
```

## Documentación

- [Guía de compilación y contribución](../构建与贡献.md) — entorno, compilación sin red, benchmarks, aceptación
- [Notas de interfaz](../接口说明.md) — configuración, progreso y comandos diarios

## Licencia

Doble licencia [Apache-2.0](../../LICENSE-APACHE) o [MIT](../../LICENSE-MIT).
