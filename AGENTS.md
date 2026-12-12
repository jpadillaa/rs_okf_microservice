# Instrucciones para agentes

## Documentación

- Conserva el contenido y el propósito de la documentación existente al reorganizarla.
- Sin emojis ni emoticonos en la documentación ni en los diagramas; los estados y los énfasis se expresan con texto, negritas y la paleta de colores de los diagramas.
- Mantén los enlaces internos actualizados cuando cambien las rutas de los documentos.
- La documentación se escribe en español. El índice está en [`docs/README.md`](docs/README.md); todo documento nuevo se enlaza desde allí.
- La especificación, las arquitecturas y el stack describen lo que hace el código. Un cambio de comportamiento actualiza el documento que lo regula en el mismo commit.
- Todo cambio de una regla de la especificación sube la versión del perfil en `crates/okf-converter/src/version.rs` y en la especificación, con su registro de cambios, en el mismo commit. La versión anterior pasa a `PREVIOUS_PROFILES` si sus bundles siguen siendo válidos, para que el validador no rechace los ya publicados.
- Cada versión del perfil tiene su esquema del frontmatter en `docs/especificacion/perfil-<versión>.schema.json`. Al subir la versión, copia el esquema anterior con el nombre nuevo y actualiza los campos que se añaden, quitan o cambian, en el mismo commit; la prueba `schema` falla si falta el de la versión actual o si un bundle de referencia no lo cumple. Se conservan el esquema de la versión actual y los anteriores cuyo contenido difiere; si el anterior solo cambia el número de versión respecto de otro que se conserva, bórralo (Git guarda su historial) y anota en el índice qué versiones cubre el que queda. Enlaza el nuevo desde el índice de la documentación y quita el borrado.
- Al cerrar un trabajo de un plan (`docs/planes/`), actualiza el [estado del proyecto](docs/estado/ESTADO_DEL_PROYECTO.md): corte, tablas afectadas y roadmap.

## Código y verificación

- Antes de cada commit, ejecuta `cargo fmt`, `cargo clippy --all-targets --locked -- -D warnings` y `cargo test --locked`.
- `crates/okf-converter/src/golden.rs` compara cada documento de `examples/` con su bundle de referencia en `examples/<formato>/esperado/`. Tras un cambio intencionado, regenera con `OKF_UPDATE_GOLDEN=1 cargo test golden` y revisa la diferencia antes de hacer commit.
- Para comprobar un XLSX por la API, compara el estado de `GET /jobs/{id}` y el ZIP de `GET /jobs/{id}/bundle` con `examples/xlsx/esperado/muestras/<nombre>/`. Compara los datos y las incidencias completos. Aplica a los Markdown la normalización de fecha, commit y duración de `crates/okf-converter/src/golden.rs` y comprueba las huellas de los binarios en `recursos.tsv`.
- Los bundles se escriben solo a través de `crates/okf-converter/src/output.rs` (frontmatter, índices, `documento.md`, informe). Ningún adaptador escribe frontmatter con plantillas de texto.
- Las variables `OKF_*` se documentan en la tabla de la arquitectura técnica, §5.
- Un cambio en un adaptador se mide también con `uv run tools/coverage.py` (ver [cobertura](docs/decisiones/COBERTURA_INDEPENDIENTE.md)). Si cambia una cifra, explícala o actualiza las listas con `--write-reference`; la cifra medida y el mínimo de `examples/coverage-thresholds.json` se actualizan a mano.
- Un cambio en el adaptador PDF se mide además con `uv run tools/exactitud.py` (ver [exactitud](docs/decisiones/EXACTITUD_DEL_TEXTO.md)), con las muestras públicas y, en local, con los originales privados. Si cambia una cifra de `examples/exactitud-thresholds.json`, explícala; se actualiza a mano. Las referencias exactas de `examples/pdf/exactitud/` las regenera `examples/pdf/create_samples.py`; las revisadas de los originales privados están en `datos_de_prueba/referencias/` y se miden con `--reference`, con el OCR activo (`OKF_OCR_ENABLED=true`); sus mínimos locales están en `datos_de_prueba/referencias/exactitud-thresholds.local.json`.
- Las pruebas del OCR necesitan los modelos en `models/ocr` (`tools/ocr_models.sh`); sin ellos se omiten en local, y la CI las exige con `OKF_REQUIRE_OCR_MODELS`. Un cambio en `crates/okf-converter/src/pdf/ocr.rs` se mide también con escaneos (ver [OCR local](docs/decisiones/OCR_LOCAL.md)) y con `tools/smoke.sh`, que convierte un PDF escaneado con el OCR activo dentro de la imagen.

## Dependencias

- `cargo deny check` debe pasar. Una excepción nueva en `deny.toml` lleva su motivo.
- Tras cambiar dependencias, sincroniza `fuzz/Cargo.lock` con `cargo update -w --manifest-path fuzz/Cargo.toml`. El flujo semanal descarga con `--locked` y comprueba que ambos lockfiles siguen intactos al terminar.
- Los modelos del OCR no se versionan (`models/` está ignorado). Se fijan por revisión y SHA-256 en `tools/ocr_models.sh` y en el `Dockerfile`; un cambio de modelo actualiza ambos en el mismo commit y repite las mediciones de [OCR local](docs/decisiones/OCR_LOCAL.md).
- Las versiones de la imagen (`Dockerfile`) están fijadas por digest y se registran en el stack.

## GitHub Actions

- En cada pull request y push a `main`, la CI comprueba el lanzador semanal con `python3 tests/test_fuzz_run.py`, el formato, Clippy y las pruebas de Rust. También ejecuta `cargo deny check licenses sources`, construye la imagen y ejecuta la prueba de humo. [Flujo CI](.github/workflows/ci.yml)
- El flujo `Programado` ejecuta `cargo deny check advisories bans` a diario. Cada lunes dedica 120 minutos a un formato, en rotación de XLSX, PPTX, DOCX y PDF. Una ejecución manual sobre `main` comprueba la revisión a la que apunta la rama y permite elegir el formato y los minutos. Al comunicar el resultado, indica el commit y el entorno de la campaña. Si se ejecutó en Actions, enlaza la ejecución. [Flujo Programado](.github/workflows/scheduled.yml) · [Criterio de cierre de C5](docs/decisiones/FUZZING.md#ci-y-criterio-de-cierre)

## Datos de prueba y privacidad

- `datos_de_prueba/` contiene originales privados y no se versiona. Al repositorio solo llegan las copias reducidas de `examples/*/corpus/`, generadas con los scripts `reduce_corpus.py`.
- El recibo `p3.pdf` nunca entra al repositorio, tampoco reducido ni como lista de palabras.
- La documentación describe un original privado por su forma y sus resultados (páginas, tipo, cifras), sin reproducir su contenido.

## Commits

- Mensajes en inglés: un asunto en imperativo y un cuerpo que explica qué cambia y por qué. Si el trabajo pertenece a un plan, nombra su identificador (por ejemplo, «Plan 1, R4»).
