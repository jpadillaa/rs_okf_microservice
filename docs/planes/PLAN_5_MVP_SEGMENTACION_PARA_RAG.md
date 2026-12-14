# Plan 5. Implementación del MVP de segmentación para RAG

**Estado al 13 de diciembre de 2026.** Plan completado. SEG0 está hecha desde el 12 de diciembre de 2026. SEG1 está hecha desde el 13 de diciembre: el validador común es la biblioteca `crates/okf-bundle`, `crates/okf-segmenter` tiene la admisión y `tools/seg_corpus.sh` genera el corpus de ZIP. SEG2 está hecha desde el 13 de diciembre: el motor común, el escritor y el verificador están en `crates/okf-segmenter` y segmentan los 32 ZIP del corpus con un lector Markdown común; las particularidades de cada formato llegan en SEG3 a SEG5. SEG3 está hecha desde el 13 de diciembre: `okf-segmenter serve` atiende `POST /v1/segmentations` con un proceso hijo por petición, reproduce el registro de `u-2` del contrato y lee las señales OCR del PDF. SEG4 está hecha desde el 13 de diciembre: las notas DOCX salen en `footnote` y citan su llamada, el material de revisión queda excluido, las notas PPTX salen en `speaker_notes` y las diapositivas ocultas se registran sin fragmentos. SEG5 está hecha desde el 13 de diciembre: las regiones grandes se leen de su CSV completo con una cita `cell` por valor y su registro JSONL, las pequeñas de su tabla o lista, cada fila es un hijo y ningún padre cruza de región. SEG6 está hecha desde el 13 de diciembre: el hijo se aísla con rlimits, Landlock y seccomp, la subida, el proceso y la descarga tienen plazos, el apagado respeta un plazo de gracia y cada petición deja métricas sin contenido; las pruebas interrumpen la subida, terminan el hijo, cortan la descarga, reinician y apagan la réplica. SEG7 está hecha desde el 13 de diciembre: la imagen del segmentador (`--target segmenter`) segmenta por HTTP los 32 ZIP del corpus y resuelve las 8033 citas, de una en una y con carga concurrente; la CI repite esa aceptación en cada pull request. Las ocho etapas tienen evidencia reproducible y el MVP queda implementado. [Aceptación](../decisiones/ACEPTACION_SEGMENTADOR.md) Ese día se añadió SEG0: el segmentador vivirá en este repositorio, como un programa y una imagen aparte dentro de un workspace de Cargo.

**Objetivo.** Entregar un microservicio que reciba por HTTP un bundle OKF publicado y devuelva fragmentos cuya evidencia pueda localizarse en el original. El MVP implementará el contrato `1.0`, los perfiles documentales `1.24.0`, `1.25.0`, `1.26.0`, `1.27.0` y `1.28.0` y la estrategia `estructura-2`, de padres e hijos con topes configurables, para PDF, DOCX, PPTX y XLSX. La estrategia plana `estructura-1` se sustituyó el 11 de diciembre de 2026, antes de empezar las etapas. La entrega termina en el ZIP verificado que recibe el cliente de ingesta. La creación del índice y la evaluación de recuperación pertenecen a la siguiente fase del pipeline. [Especificación del MVP](../especificacion/SEGMENTACION_PARA_RAG.md) · [Arquitectura técnica](../arquitectura/ARQUITECTURA_TECNICA_SEGMENTACION_PARA_RAG.md)

## Secuencia de implementación

| Etapa | Entrega verificable | Requiere |
| --- | --- | --- |
| SEG0 | Workspace de Cargo con el conversor como crate propio, sin cambios de comportamiento | Nada |
| SEG1 | Validador compartido y corpus de entrada reproducible | SEG0, perfil y ejemplos del productor |
| SEG2 | Motor común, escritor y verificador del resultado | SEG1 |
| SEG3 | Primera petición HTTP completa con una cita PDF | SEG2 |
| SEG4 | Citas de bloques DOCX y formas PPTX | SEG3 |
| SEG5 | Citas de filas y celdas XLSX | SEG3 |
| SEG6 | Operación aislada, reintentos y recuperación de recursos | SEG3 |
| SEG7 | Aceptación de la imagen con los cuatro formatos y medición de capacidad | SEG4, SEG5 y SEG6 |

El primer hito observable es SEG3. El PDF `informe_tecnico` ya tiene un fragmento esperado con texto, caja, intervalo UTF-8 e identificador. Esto permite probar la ruta real de descarga, segmentación y entrega antes de incorporar las particularidades de los demás formatos. A partir de ese hito, SEG4, SEG5 y SEG6 pueden avanzar de forma independiente.

## SEG0. Convertir el repositorio en un workspace

**Decisión.** El segmentador se implementa en este repositorio y se despliega por separado. Comparte con el conversor el contrato del bundle: un cambio de perfil, el validador que lo comprueba, los ejemplos de `examples/` y la CI se mantienen en un mismo commit, sin copias que diverjan ni paquetes que versionar entre repositorios. Cada servicio tiene su ejecutable y su imagen, porque sus cargas son distintas: el conversor necesita OCR, render de PDF y aislamiento por seccomp, y el segmentador, solo el validador y el tokenizador. Un repositorio aparte se justificaría si otro equipo lo mantuviera, si exigiera otro lenguaje o si OKF tuviera productores de terceros. [Unidad de despliegue](../arquitectura/ARQUITECTURA_TECNICA_SEGMENTACION_PARA_RAG.md#1-unidad-de-despliegue-y-fronteras)

**Entrega.** Convertir la raíz en un workspace de Cargo y mover el conversor actual a `crates/okf-converter` sin cambiar su comportamiento: mismo ejecutable `okf-microservice`, mismos subcomandos, variables `OKF_*`, versión del perfil y salida. El paquete del segmentador (`crates/okf-segmenter`) y la biblioteca compartida (`crates/okf-bundle`) se crean en SEG1 y SEG2. Actualizar en el mismo cambio el `Dockerfile`, `compose.yaml`, los flujos de GitHub Actions, `fuzz/` y su lockfile, `tools/`, `deny.toml` y las rutas a `src/` de la documentación, `AGENTS.md` y `CLAUDE.md`. Esta etapa no toca la especificación OKF.

**Criterios de aceptación**

- `cargo fmt`, `cargo clippy --all-targets --locked -- -D warnings` y `cargo test --locked` pasan desde la raíz del workspace, con el mismo número de pruebas que antes del movimiento. Los golden pasan sin regenerar.
- `cargo deny check` pasa sin excepciones nuevas. `fuzz/Cargo.lock` queda sincronizado y los objetivos de fuzzing compilan. `python3 tests/test_fuzz_run.py` pasa.
- La imagen del conversor se construye con el mismo comando documentado y `tools/smoke.sh` termina como antes, incluido el PDF escaneado con OCR. Las cifras de `uv run tools/coverage.py` y `uv run tools/exactitud.py` no cambian.
- Ningún enlace interno de la documentación apunta a una ruta desaparecida.

## SEG1. Extraer el validador y preparar las entradas

**Entrega.** Extraer del conversor, como crate `crates/okf-bundle` del workspace, una biblioteca Rust versionada que valide el contenedor, el original incluido, las identidades, las relaciones y los localizadores. Mantener el comando existente como consumidor de la biblioteca. Añadir en el segmentador la admisión explícita de los perfiles y la validación en ejecución del frontmatter y de los archivos PDF, PPTX, DOCX y XLSX `block_spans` contra el esquema empacado de la versión de cada bundle. Preparar la generación de ZIP a partir de los originales públicos y registrar la revisión y configuración del productor. [Validador del productor](../../crates/okf-converter/src/validate.rs) · [Esquema del perfil](../especificacion/perfil-1.28.0.schema.json)

**Criterios de aceptación**

- Comparar los resultados del comando antes y después de la extracción sobre los 32 ejemplos y los casos inválidos de sus pruebas actuales. Deben conservarse la aceptación, el rechazo y la compatibilidad previa del productor.
- Ante un ZIP ilegible, un límite excedido, un perfil o formato incompatible, una huella discordante o un localizador alterado, la biblioteca o la capa de admisión devuelve la causa tipada correspondiente. Un perfil anterior válido para el productor se identifica como `unsupported_profile` en el segmentador.
- El corpus de integración contiene ZIP completos publicados mediante `GET /jobs/{id}/bundle`. Las carpetas `esperado/` sirven para contrastar resultados, ya que normalizan campos y representan algunos binarios mediante huellas. [Pruebas de referencia](../../crates/okf-converter/src/golden.rs)

## SEG2. Implementar el motor común y el contrato de salida

**Entrega.** Construir el inventario ordenado de unidades y el lector Markdown que asocia marcas al bloque antes de limpiarlo. Representar por separado el texto citable y los separadores de presentación. Implementar la formación de padres e hijos, la composición de `embed_text`, el cálculo de identidades, la lectura y validación de los topes desde el entorno o un archivo de variables, y un solo escritor para `manifest.json`, `parents.jsonl`, `chunks.jsonl` y `conversion-report.md`. El verificador releerá la entrega antes de autorizar su devolución.

**Criterios de aceptación**

- Con casos de párrafos, listas, tablas y código, el conteo ordinario coincide con `cl100k_base` de `tiktoken 0.9.0`. Probar entradas de un token menos, igual y uno más que cada tope, acentos, caracteres multibyte y tokens especiales literales. Los cortes conservan el contenido sustantivo, la sangría del código y los límites de unidad, subsección y canal. Cada padre tiene entre 1 token y `OKF_SEG_PARENT_MAX_TOKENS`, y cada hijo entre 1 y `OKF_SEG_CHILD_MAX_TOKENS`; los hijos de un padre cubren su texto citable sin solaparse.
- Cada `embed_text` termina en el `text` de su hijo, su contexto sigue el orden y el límite de la especificación (prueba con una ruta de títulos que lo excede) y una tabla dividida lleva su cabecera en `columns` desde la segunda parte, sin repetirla en `text`.
- Con los valores por defecto (2000 y 256) y con otros leídos de un archivo de variables, la entrega respeta los topes y los declara en `strategy_params`. Cambiar un tope cambia `strategy_sha256` y todos los identificadores. Un valor no entero, por debajo de 64 para el hijo, por encima de 512 para el hijo o fuera de 4 × hijo a 8000 para el padre impide arrancar.
- Una nota `okf-generated` se excluye junto con su bloque. El mismo marcador dentro de código se conserva literalmente. Cada intervalo `[start_byte, end_byte)` selecciona el pasaje esperado en el UTF-8 del texto definitivo, incluso después de un corte.
- Un lector de prueba independiente recalcula `bundle_sha256`, `strategy_sha256`, `result_id`, `parent_id` y `chunk_id` conforme al contrato. Comprueba el orden y los ordinales desde 1 por unidad, la suma de recuentos, que cada hijo resuelve a un padre de su unidad, los cuatro archivos del ZIP y la igualdad byte a byte del informe.
- Un caso por aviso comprueba `excluded_by_policy`, `no_text`, `coarse_citation` y `uncitable_text`. Solo el último produce `segmentation_status: partial`. Un origen `partial` conserva su `source_status` aunque se segmente todo el texto elegible. Una entrada válida sin texto produce un manifiesto con sus unidades y dos JSONL de cero bytes.

## SEG3. Completar el primer recorrido HTTP con PDF

**Entrega.** Conectar el servidor síncrono Rust/Axum/Tokio y el proceso hijo con el adaptador PDF. El padre reserva el cupo, recibe el ZIP por bloques y supervisa al hijo. El hijo resuelve los localizadores del concepto y sus archivos de cajas, segmenta y verifica. El padre inicia la descarga cuando la salida está cerrada y verificada.

**Criterios de aceptación**

- Convertir `informe_tecnico.pdf` con la configuración de referencia, incluido el OCR desactivado. Enviar su ZIP a `POST /v1/segmentations` y obtener `200 application/zip`. El registro de `u-2` coincide con el ejemplo completo del contrato, incluido el intervalo `[0, 204)`, la caja de la página 1, el `parent_id` y el `chunk_id` con los topes por defecto. [Pasaje PDF](../../examples/pdf/esperado/muestras/informe_tecnico/contenido/seccion-001.md) · [Caja esperada](../../examples/pdf/esperado/muestras/informe_tecnico/contenido/seccion-001.spans.json)
- Un bloque que cruce dos páginas conserva ambas cajas al dividirse. Una transcripción identificada conserva la señal de OCR con su alcance original. Un escaneo solo visual con cero texto elegible devuelve cero fragmentos.
- La API responde `415 unsupported_media_type` para un tipo incorrecto, `400 invalid_archive` para un ZIP ilegible y `422` con `unsupported_profile`, `unsupported_format` o `invalid_bundle` según el caso. Los errores tienen `code` y `message` en JSON. Un fallo de verificación previo a la descarga deja la salida privada.

## SEG4. Incorporar DOCX y PPTX

**Entrega.** Conectar ambos adaptadores al motor y al escritor comunes. En DOCX, distinguir la vista final de las notas y del material de revisión. En PPTX, reconocer la visibilidad antes de descartar notas editoriales y separar contenido presentado y notas del orador.

**Criterios de aceptación**

- En `guia_tecnica`, el pasaje sobre `F_1` resuelve al bloque `b-7` de «Fundamentos». En `informe_revisado`, una nota con llamada inequívoca sale en `footnote` y el material eliminado, oculto o de revisión queda excluido del cuerpo buscable. Una lista con marcador compartido conserva su intervalo estructural. [Referencia DOCX](../../examples/docx/esperado/muestras/guia_tecnica/contenido/seccion-002.md)
- En `rich`, la ecuación `E=mc^2+a/b` cita la forma 4 de la diapositiva 1 y conserva su geometría disponible. En `multiple`, las notas salen en `speaker_notes` con cita a la diapositiva. La diapositiva oculta figura con `excluded_by_policy` y cero fragmentos. Un elemento sin marcador propio no hereda la forma anterior. [Referencia PPTX](../../examples/pptx/esperado/fixtures/rich/contenido/slide-001.md)

## SEG5. Incorporar XLSX y comprobar la cita de celda

**Entrega.** Leer las regiones pequeñas desde sus tablas o listas. Para una región grande, recorrer el CSV completo y asociar los registros JSONL por dirección de celda. Procesar cada región una vez y conservar la visibilidad heredada de su hoja. Cuando la asociación requiera almacenamiento auxiliar, limitarlo a la región y a la petición.

**Criterios de aceptación**

- En `ventas_trimestrales`, la hoja «Detalle» aporta sus 300 filas de datos una vez cada una. En la fila 250, los bytes `[140, 146)` seleccionan `777.75`. La cita devuelve `precision = cell`, `cell_range = F250`, el localizador `region` y la fórmula `=D250*E250` en `cell_record`. La muestra Markdown no duplica las primeras diez filas. [Región de referencia](../../examples/xlsx/esperado/muestras/ventas_trimestrales/contenido/hoja-002-region-01.md) · [Datos por celda](../../examples/xlsx/esperado/muestras/ventas_trimestrales/assets/hoja-002-region-01-celdas.jsonl)
- Verificar las direcciones con una región que empiece fuera de A1, una fila vacía, un campo CSV multilínea y registros JSONL en otro orden. Una celda larga se divide conservando su encabezado y su cita. Si solo se demuestra la región, la cita tiene precisión `span`.
- Una hoja oculta y sus regiones quedan inventariadas y excluidas. `libro_con_perdidas` conserva el informe y el estado parcial del origen. Una fórmula sin valor almacenado conserva la expresión identificable. Un ZIP al que le falte el CSV obligatorio recibe `422 invalid_bundle`.

## SEG6. Aislar las peticiones y demostrar la recuperación

**Entrega.** Completar el ciclo de vida del supervisor, con un cupo inicial por réplica, temporales privados, límites de tiempo y recursos, aislamiento Linux del hijo con Landlock y seccomp, apagado ordenado y limpieza al reiniciar. Instrumentar tiempos por etapa, bytes, cupos, formatos, avisos, fragmentos y máximos de memoria y disco.

**Criterios de aceptación**

- Probar los límites de bytes recibidos, expansión real y número de entradas. Los excesos dan `413 limit_exceeded`. Con un cupo ocupado, una petición adicional a la misma réplica obtiene `503 temporarily_unavailable`. El mismo código cubre el agotamiento temporal de disco o la interrupción transitoria antes de responder.
- Interrumpir una subida, terminar el hijo durante el procesamiento y cortar una descarga. Tras cada caso se recuperan cupo y espacio y un reintento con el ZIP íntegro puede terminar. Al reiniciar se eliminan los restos de la réplica. Durante el apagado cesan las admisiones y se respeta el plazo de las peticiones activas.
- En la imagen Linux, comprobar que el hijo trabaja con cuenta sin privilegios, sin sockets ni acceso a los temporales de otra petición. Usar valores de prueba reconocibles y verificar que el texto, `access`, `document_key` y los identificadores de contenido quedan fuera de registros y etiquetas de métricas.
- En dos réplicas con capacidad disponible, enviar el mismo ZIP simultáneamente y comparar el manifiesto lógico y las líneas ordenadas. Con archivos idénticos y permisos o claves de documento diferentes, cada entrega conserva su asociación. Comprobar la ausencia de campos opcionales y los bytes UTF-8 de `access` decodificado en el manifiesto y en cada fragmento.

## SEG7. Aceptar el MVP con el corpus completo

**Entrega.** Empaquetar el ejecutable, el esquema y el vocabulario local en la imagen. Ejecutar la integración completa por HTTP y conservar los resultados con las revisiones del productor y del segmentador, la configuración de conversión y el entorno de la prueba.

**Criterios de aceptación**

- Procesar los **32 ZIP publicados** correspondientes a 13 PDF, 9 DOCX, 7 PPTX y 3 XLSX. En cada entrega, verificar los criterios de SEG2 y resolver el **100 % de las citas** desde el intervalo UTF-8 del fragmento hasta el localizador del concepto y el original identificado por su huella. Contrastar además el contenido de los pasajes conocidos de SEG3 a SEG5.
- Reempaquetar un mismo contenido cambiando los bytes del ZIP. Cambian `bundle_sha256` y `result_id`, y los fragmentos con idéntica unidad, ordinal y texto conservan su `chunk_id`. Probar además dos bundles válidos con el mismo `conversion_id`, contenido OCR distinto y `reproducible: false`. Deben distinguirse por `result_id`.
- Medir por formato tiempo por etapa, tamaño de entrada y salida, memoria máxima del hijo y máximo de disco temporal con una petición y bajo carga concurrente. Registrar los límites de despliegue elegidos y el comportamiento observado al alcanzarlos.

**Cierre del plan.** El MVP se podrá declarar implementado cuando las ocho etapas cuenten con evidencia reproducible sobre la revisión evaluada. Al cerrar cada entrega se actualizarán el corte, las tablas afectadas y el roadmap del [estado del proyecto](../estado/ESTADO_DEL_PROYECTO.md).
