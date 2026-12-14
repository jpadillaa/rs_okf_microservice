# Arquitectura técnica del microservicio OKF

**Propósito.** Convertir un archivo PDF, DOCX, XLSX o PPTX en un bundle OKF v0.2 mediante un trabajo asíncrono. Este documento define componentes y despliegue, sin elegir lenguaje, servidor, base de datos ni sistema de colas. El contenido del bundle se rige por la [especificación OKF documental](../especificacion/ESPECIFICACION_OKF.md); las etapas de conversión se describen en la [arquitectura conceptual](ARQUITECTURA_CONCEPTUAL_MICROSERVICIO_OKF.md).

## 1. Unidad de despliegue

Una instalación local del microservicio ejecuta **dos procesos del mismo sistema**: API y worker. Ambos acceden a un almacenamiento persistente local para trabajos y archivos. Se empieza con **un worker**; el registro persistente de trabajos actúa como cola durable y no exige un intermediario adicional.

```mermaid
flowchart TD
    C["Cliente"] --> A["Proceso API"]
    A --> P["Trabajos y archivos persistentes"]
    P --> W["Proceso worker"]
    W --> X["Conversión y validación"]
    X --> P
    P --> A
```

El despliegue inicial ocupa un solo nodo. Si se añaden workers en ese nodo, todos deben coordinar la asignación de trabajos sobre el mismo registro. Un despliegue multinodo exige almacenamiento compartido y coordinación distribuida; queda fuera de este alcance inicial.

### Procesos y frontera de aislamiento

Las etapas de la [arquitectura conceptual](ARQUITECTURA_CONCEPTUAL_MICROSERVICIO_OKF.md) se reparten entre tres procesos. Solo el proceso de conversión abre el documento, y es el único sin red ni credenciales.

```mermaid
flowchart LR
    CLI["Cliente"] <--> API
    subgraph RED["Con acceso a PostgreSQL por la red interna"]
        API["API<br/>Recepción y registro<br/>consulta y descarga"]
        SUP["Worker (supervisor)<br/>reclama, vigila<br/>y publica"]
    end
    subgraph AISLADO["Sin red ni credenciales"]
        CONV["okf-microservice convert<br/>inspección, extracción, OCR,<br/>reconciliación, ensamblado<br/>y validación"]
    end
    DB[("PostgreSQL<br/>trabajos")]
    FS[("Almacén<br/>originales, intentos<br/>y publicados")]
    API <--> DB
    SUP <--> DB
    API <--> FS
    SUP <--> FS
    SUP -- "lanza un hijo por trabajo" --> CONV
    CONV -- "resultado y bundle.zip" --> SUP
    CONV -. "solo el original y<br/>su carpeta de intento" .-> FS
```

El detalle de esta frontera (qué la cruza, el orden de las capas, el motivo de cada una y las diferencias entre Linux y macOS) está en [Frontera del proceso de conversión](#frontera-del-proceso-de-conversión-plan-2-c3-y-c4). La derivación de `conversion_id` y `unit_id`, y su diferencia con `job_id`, está en [Identificadores de la conversión y de sus unidades](#identificadores-de-la-conversión-y-de-sus-unidades-plan-3-i1).

## 2. Componentes y responsabilidades

| Componente | Responsabilidad |
| --- | --- |
| **API** | Recibir y limitar el archivo; comprobar el formato admitido; conservar el original; registrar el trabajo; devolver su identificador; consultar estado e informe; entregar únicamente el bundle publicado. |
| **Registro de trabajos** | Mantener identidad, estado, intento, propietario temporal, vencimiento de la asignación, incidencias y referencias a los archivos. Su actualización debe impedir que dos workers reclamen el mismo trabajo vigente. |
| **Almacén de archivos** | Separar originales inmutables, áreas privadas por intento y bundles finales. Mantenerlos después de reinicios; retención optativa por `OKF_RETENTION_DAYS`, desde la finalización (§5). |
| **Worker** | Reclamar trabajos, renovar su asignación, ejecutar la conversión, registrar avance, clasificar fallos, validar y publicar. |
| **Núcleo de conversión** | Inspección, adaptador por formato, modelo documental intermedio, reconciliación editorial y ensamblado OKF. Puede procesar documentos largos por partes sin convertir esas partes en conceptos finales. |
| **Validadores** | Evaluar por separado conformidad OKF e integridad editorial; producir el informe y el estado final `complete`, `partial` o `failed`. |

## 3. Ciclo de un trabajo

1. La API guarda el original sin modificar y crea un trabajo `queued`. La operación debe ser recuperable: tras una interrupción, ningún trabajo aceptado puede quedar con un original inaccesible.
2. El worker reclama de forma exclusiva el trabajo, registra un intento y procesa en un espacio privado de ese intento. Renueva periódicamente la asignación mientras trabaja.
3. Si el worker se interrumpe y vence su asignación, otro intento puede retomar desde un punto verificado o reprocesar el original. Los intentos no comparten archivos temporales.
4. El worker ensambla el bundle candidato y ejecuta ambas validaciones. Un incumplimiento de OKF impide publicarlo; las pérdidas editoriales localizadas y declaradas permiten `partial`.
5. Se publica el bundle completo mediante una operación atómica o un equivalente que impida lecturas parciales. Después se registra el estado final y su referencia. Si una interrupción separa ambos pasos, la recuperación reconcilia la referencia y el resultado sin crear dos publicaciones.

Estados: `queued → processing → complete | partial | failed`; el paso 4 ocurre dentro de `processing` y no se registra como estado aparte. `received` puede representar la recepción anterior al registro durable, pero no es un trabajo aceptado hasta conservar el original y su registro. Los reintentos son acotados y distinguen errores recuperables de errores definitivos. La consulta de estado muestra el intento vigente y, al terminar, el informe de conversión.

## 4. Reglas operativas verificables

- El identificador de trabajo permite consultar estado y descargar solo un resultado final publicado; una petición de recepción no espera a que termine la conversión.
- El original, el registro y los bundles finales sobreviven al reinicio de cualquiera de los dos procesos. No se depende de memoria de proceso para recuperar trabajos aceptados.
- La reclamación exclusiva y el vencimiento de la asignación permiten recuperar trabajos abandonados; los reintentos no duplican conceptos ni mezclan artefactos de intentos.
- Se establecen límites configurables de tamaño de entrada, trabajos simultáneos, uso de recursos y tiempo de extracción. La admisión y el worker aplican control de carga.
- Los archivos de entrada se tratan como datos no confiables: se limitan expansión y recursos, se evita ejecutar contenido incrustado y se registran errores de extracción sin omitir contenido sustantivo en silencio.
- Se conservan referencias al original y un informe de cobertura. La aceptación del resultado requiere los dos controles de calidad definidos en la especificación OKF documental.

## 5. Implementación en las entregas PPTX, DOCX, XLSX y PDF

**Exploración y pruebas de la API.** El mismo proceso HTTP sirve Swagger UI en `GET /docs/` (`/docs` redirige allí) y su contrato OpenAPI en `GET /api-docs/openapi.json`. El contrato se genera a partir de las anotaciones de los handlers y los tipos serializados. La interfaz sirve sus recursos embebidos, sin CDN ni envío a un validador externo, y ejecuta las peticiones sobre el mismo origen, sin configurar CORS ni una segunda aplicación. No añade autenticación; conserva las condiciones de acceso del servicio. La guía de uso está en el [README](../../README.md#probar-los-endpoints-con-swagger-ui).

El formulario de `POST /jobs` indica que solo `file` es obligatorio y que basta con elegir el archivo y pulsar **Execute**. Los campos `document_key` y `access` tienen ejemplos de presentación vacíos para evitar que Swagger genere valores de muestra; no tienen valores por defecto. Un plugin local de Swagger, embebido en el binario, deja **Send empty value** desmarcado inicialmente; por tanto, se omiten al seleccionar solo el archivo. La casilla sigue disponible para un envío vacío explícito. Sus restricciones se conservan si el usuario los rellena.

`OKF_SWAGGER_ENABLED` controla ambas rutas al arrancar: `true` (también si no se define) las habilita; `false` omite Swagger, todos sus recursos y el contrato OpenAPI del router, por lo que responden `404`. Un valor distinto de `true` o `false` impide arrancar con un error de configuración. Los endpoints de trabajos, salud y métricas no dependen de esta opción. Tras editar `.env`, hay que reiniciar el proceso API o recrear su contenedor con `docker compose up -d --no-deps --force-recreate api`; un simple `restart` de Compose no recarga el archivo de variables.

| Operación documentada | Entrada y respuesta |
| --- | --- |
| `POST /jobs` | Formulario `multipart/form-data` con archivo `file` y, opcionales, `document_key` y `access` (antes o después del archivo); `202` con `job_id` y `queued`. El original se escribe en disco a medida que llega, con su SHA-256 calculado en el mismo paso, sin reunirlo en memoria. Documenta los rechazos `400` (formulario, nombre, archivo vacío, `document_key` no admitida o `access` que no es JSON, supera `OKF_MAX_ACCESS_BYTES` o se repite), `413` (tamaño), `415`, `429`, `500` y `507`; un rechazo borra lo escrito. |
| `GET /jobs?document_key=…` | `200` con los trabajos de esa clave en orden de llegada: `job_id`, estado, SHA-256 del original, `conversion_id` (o `null`) y fecha de subida en ISO 8601; lista vacía si no hay ninguno; `400` sin clave o con una no admitida. |
| `GET /jobs/{id}` | Identificador del trabajo; `200` con estado, intento, error, versiones, `conversion_id`, `document_key` y `access`; `404` si no existe, `500` si falla la consulta. |
| `GET /jobs/{id}/bundle` | `200` con ZIP, `Content-Length` y `Content-Disposition` de descarga para `complete`/`partial`, enviado por partes desde el archivo; `404` si no existe o no está publicado, `410` si expiró y `500` ante un error de lectura. |
| `GET /health` | `200` o `503` con las comprobaciones de PostgreSQL, almacenamiento y latido del worker. |
| `GET /metrics` | `200` en texto Prometheus 0.0.4; `500` ante un error de consulta. |

**Persistencia PostgreSQL.** Único motor, mediante SQLx y un pool asíncrono de cinco conexiones por proceso (adquisición limitada a cinco segundos). Las tablas de trabajos, latidos y métricas se crean con migraciones embebidas, coordinadas entre procesos. La reclamación usa una transacción corta con `FOR UPDATE SKIP LOCKED`; publicación, recuperación y limpieza protegen también sus cambios de archivos con bloqueos de fila. Véase [la decisión de migración](../decisiones/MIGRACION_POSTGRESQL.md).

**Archivo de variables.** Se carga `.env` del directorio actual o el archivo indicado por `--env-file`, antes de crear hilos; las variables ya exportadas tienen prioridad. El hijo `convert` no carga ese archivo y recibe un entorno limitado sin credenciales. Compose tiene un servicio PostgreSQL y volúmenes separados para base y documentos. El supervisor accede a la base por una red interna; en Linux, el hijo instala seccomp para rechazar sockets, conexiones, `ptrace` e `io_uring_setup` antes de leer documentos. Si no puede instalarlo, falla. Landlock y los límites de recursos se conservan; seccomp no se aplica en macOS.

La primera entrega implementó la ruta completa con PPTX; la segunda añadió el adaptador DOCX, la tercera el adaptador XLSX y la cuarta el adaptador PDF, todos sobre la misma cola, el mismo worker y el mismo validador.

**Conversión aislada.** El worker ejecuta cada conversión en un proceso hijo (`okf-microservice convert`, subcomando interno) y lo vigila cada 100 ms. Lo termina si su memoria residente supera el límite o si vence el plazo. La memoria se mide en `/proc` en Linux y con `ps` en otros sistemas; si no puede medirse, el worker no arranca. El límite de memoria es la garantía de recursos: el número de diapositivas no la predice, porque el consumo depende de las imágenes (ver [Decisión de renderizado PPTX](../decisiones/RENDERIZADO_PPTX_MEDICIONES.md)). Cada worker convierte un trabajo a la vez; la concurrencia se controla con el número de workers. La validación ocurre dentro de `processing`, antes de publicar, y no se registra como estado aparte. El diagrama de esta frontera, lo que la cruza y el motivo de cada capa están en [Frontera del proceso de conversión](#frontera-del-proceso-de-conversión-plan-2-c3-y-c4).

| Variable | Predeterminado | Efecto |
| --- | ---: | --- |
| `OKF_DATABASE_URL` | Obligatoria | URL PostgreSQL de API y worker; admite parámetros TLS. Se carga desde `.env`, `--env-file` o el entorno (que tiene prioridad). |
| `OKF_DATABASE_URL_DOCKER` | En `.env.example` | Conexión que Compose pasa como `OKF_DATABASE_URL`; por defecto usa el host interno `postgres`. No la interpreta el binario. |
| `OKF_TEST_DATABASE_URL` | Obligatoria para pruebas de persistencia | Base desechable de pruebas; cada caso usa un esquema aislado. Nunca se sustituye por la conexión del servicio. |
| `OKF_DATA_DIR` | `data` (`/data` en la imagen) | Raíz de originales, intentos y publicaciones; la base está en PostgreSQL. |
| `OKF_SWAGGER_ENABLED` | `true` | `true` habilita Swagger UI y OpenAPI; `false` deshabilita `/docs`, `/docs/`, sus recursos y `/api-docs/openapi.json` (`404`). Se lee al arrancar; admite solo `true` o `false`. |
| `OKF_SEG_PARENT_MAX_TOKENS` | `2000` | Segmentador: tope de tokens de `text` de un padre, de 4 × `OKF_SEG_CHILD_MAX_TOKENS` a 8000. Se lee del entorno o del archivo de variables; un valor no entero o fuera de rango impide arrancar. |
| `OKF_SEG_CHILD_MAX_TOKENS` | `256` | Segmentador: tope de tokens de `text` de un hijo, de 64 a 512. Mismas reglas de lectura. |
| `OKF_SEG_ADDR` | `0.0.0.0:8090` | Segmentador: dirección de escucha de `okf-segmenter serve`. |
| `OKF_SEG_PORT` | 8090 | Segmentador en Compose (perfil `segmentador`): puerto de `127.0.0.1` que publica el servicio; no lo lee el ejecutable. |
| `OKF_SEG_WORK_DIR` | `<temporal>/okf-segmenter` | Segmentador: área temporal de las peticiones; sus restos `req-*` se borran al arrancar. |
| `OKF_SEG_SLOTS` | 1 | Segmentador: peticiones simultáneas por réplica; sin cupo libre, `503`. |
| `OKF_SEG_TIMEOUT_S` | 300 | Segmentador: duración máxima del proceso hijo de una petición. |
| `OKF_SEG_MAX_UPLOAD_MB` | 512 | Segmentador: bytes comprimidos máximos de la entrada (`413`). |
| `OKF_SEG_MAX_ZIP_ENTRIES`, `OKF_SEG_MAX_ZIP_ENTRY_MB`, `OKF_SEG_MAX_ZIP_TOTAL_MB` | 20000, 512, 2048 | Segmentador: entradas, tamaño expandido de una entrada y total expandido del ZIP (`413`). Las variables numéricas del segmentador se leen del entorno o del archivo de variables; un valor no entero o cero impide arrancar. |
| `OKF_SEG_UPLOAD_TIMEOUT_S` | 300 | Segmentador: plazo para recibir el cuerpo completo; al vencer, `503` y se descarta la petición. |
| `OKF_SEG_DOWNLOAD_TIMEOUT_S` | 300 | Segmentador: plazo de la descarga; al vencer, se corta la respuesta y se liberan el cupo y el directorio aunque el cliente no lea. |
| `OKF_SEG_SHUTDOWN_GRACE_S` | 30 | Segmentador: plazo de las peticiones activas al recibir SIGTERM o SIGINT; al vencer, se cancelan y sus hijos terminan. |
| `OKF_SEG_MAX_MEMORY_MB` | 2048 | Segmentador: memoria del proceso hijo. En Linux, `RLIMIT_AS` del doble más 128 MiB; una asignación rechazada responde `413`. |
| `OKF_SEG_MAX_CPU_S` | `OKF_SEG_TIMEOUT_S` | Segmentador: tiempo de CPU del hijo (`RLIMIT_CPU`); superarlo responde `413`. |
| `OKF_SEG_MAX_OUTPUT_MB` | 1024 | Segmentador: tamaño máximo de un archivo que escribe el hijo (`RLIMIT_FSIZE`); superarlo responde `413`. |
| `OKF_SEG_CORPUS` | sin definir | Solo pruebas del segmentador: carpeta del corpus que genera `tools/seg_corpus.sh`; con ella, las pruebas de integración admiten, segmentan y verifican cada ZIP de su `manifest.json`. Sin ella, se omiten. |
| `OKF_UPDATE_GOLDEN` | sin definir | Solo pruebas: su presencia regenera los golden; no modifica listas ni umbrales de cobertura. |
| `OKF_CORPUS_DIR` | `examples/pptx/corpus` | Solo pruebas PPTX: carpeta del corpus alternativo local. |
| `OKF_DOCX_CORPUS_DIR` | `examples/docx/corpus` | Solo pruebas DOCX: carpeta del corpus alternativo local. |
| `OKF_PDF_CORPUS_DIR` | `examples/pdf/corpus` | Solo pruebas PDF: carpeta del corpus alternativo local. |
| `OKF_MAX_MEMORY_MB` | 500 | Memoria residente máxima; en Linux, RLIMIT_AS limita además el espacio de direcciones a 2 × este valor + 128 MiB. |
| `OKF_MAX_OUTPUT_MB` | 512 | Tamaño máximo de cada archivo escrito por el conversor (RLIMIT_FSIZE). |
| `OKF_BUILD_COMMIT` | HEAD Git, o `unknown` sin repositorio | Solo en compilación: SHA de 40 caracteres que identifica el conversor. En Docker se pasa como `--build-arg`; la CI lo fija. |
| `OKF_FONT_PATH` | búsqueda de fuente instalada | Archivo TrueType que puede leer el renderizador PPTX, también con Landlock. |
| `OKF_MAX_SLIDES` | 300 | Diapositivas máximas por presentación. |
| `OKF_MAX_BLOCKS` | 50000 | Bloques máximos (párrafos y tablas de primer nivel) por documento DOCX. |
| `OKF_MAX_CELLS` | 1000000 | Celdas con contenido máximas por libro XLSX. |
| `OKF_MAX_PAGES` | 2000 | Páginas máximas por documento PDF. |
| `OKF_CONVERSION_TIMEOUT_S` | 300 | Duración máxima de una conversión; con el OCR activo, también su presupuesto de tiempo (ver `OKF_OCR_MAX_PAGES`). |
| `OKF_CONVERSION_THREADS` | 1 | Hilos con los que una conversión PDF lee el texto, codifica las imágenes, renderiza las vistas y transcribe con OCR las páginas escaneadas (en grupos de tantas páginas como hilos): cada hilo procesa un tramo de ocho páginas con su propio documento abierto, porque pdf_oxide no admite el uso simultáneo de uno, y los resultados se escriben en orden, de modo que el bundle es idéntico con cualquier número de hilos. Cada hilo suma la memoria de un documento abierto (unas dos veces el tamaño del PDF) y la de sus páginas; súbase `OKF_MAX_MEMORY_MB` en proporción. Entre 1 y 64. |
| `OKF_MAX_CPU_S` | plazo × hilos | Tiempo de CPU máximo del proceso de conversión, sumados sus hilos (`RLIMIT_CPU`). Sin declarar, `OKF_CONVERSION_TIMEOUT_S` × `OKF_CONVERSION_THREADS`, para que una conversión con varios hilos no agote la CPU antes que el plazo. Mayor que 0. |
| `OKF_RETENTION_DAYS` | 0 (desactivada) | Días completos desde la finalización para expirar trabajos `complete`, `partial` o `failed`; sin variable o con 0 se conservan los archivos. |
| `OKF_SHUTDOWN_GRACE_S` | 30 | Plazo de gracia del worker tras SIGTERM/SIGINT; 0 interrumpe sin espera adicional. |
| `OKF_MAX_ATTEMPTS` | 3 | Intentos máximos ante fallos transitorios. |
| `OKF_MAX_UPLOAD_MB` | 100 | Tamaño máximo de un archivo subido, en MiB; por encima, la API responde `413`. |
| `OKF_MAX_QUEUED` | 0 | Trabajos sin terminar (`queued` o `processing`) a partir de los cuales la API responde `429`; 0 no limita. |
| `OKF_MIN_FREE_MB` | 0 | Espacio libre mínimo del volumen de datos, en MiB, por debajo del cual la API responde `507`; 0 no lo comprueba. |
| `OKF_MAX_ZIP_ENTRY_MB` | 128 | Tamaño descomprimido máximo de una parte de un paquete OOXML, en MiB. |
| `OKF_MAX_ZIP_TOTAL_MB` | 512 | Tamaño descomprimido máximo de un paquete OOXML, en MiB. |
| `OKF_MAX_ZIP_ENTRIES` | 4096 | Partes máximas de un paquete OOXML. |
| `OKF_OCR_ENABLED` | `true` | `true` aplica el OCR local a las páginas PDF escaneadas sin capa de texto; el adaptador decide qué páginas lo necesitan y la API no cambia. Admite solo `true` o `false`. Con `true`, el worker no arranca si faltan los modelos o no se pueden cargar; la imagen Docker los incluye, y en el host se descargan con `tools/ocr_models.sh` o se declara `false`. Las pruebas, los bundles de referencia y el fuzzing convierten sin OCR (`Config::default()`), porque su resultado depende de los modelos. |
| `OKF_OCR_MODELS_DIR` | `/usr/local/share/okf/ocr` (la ruta de la imagen) | Directorio con `det.onnx`, `rec.onnx` y `dict.txt`, y `det-server.onnx` para `OKF_OCR_MODEL=server`; `tools/ocr_models.sh` los descarga y verifica para el binario en el host (`models/ocr` en `.env.example`; con `--server`, también la detección de servidor). La imagen incluye los cuatro. Compose fija la ruta de la imagen para el worker. Landlock permite leerlo al hijo cuando el OCR está activo. Las pruebas lo usan como origen de los modelos, con `models/ocr` por defecto. |
| `OKF_OCR_MODEL` | `mobile` | Modelo de detección de las líneas de texto: `mobile` (PP-OCRv3 móvil) o `server` (PP-OCRv5 de servidor). `server` lee mejor los escaneos degradados y a varias columnas, con unas dos veces el tiempo y unas tres veces la memoria; en escaneos limpios los dos leen lo mismo ([OCR local, §7](../decisiones/OCR_LOCAL.md#7-detección-de-servidor-okf_ocr_model)). El reconocimiento es el mismo. Otro valor impide arrancar; con el OCR activo, el worker no arranca si falta la detección del modelo elegido. La huella declarada en `conversion_settings.ocr.det_sha256` es la de la detección usada. |
| `OKF_OCR_MAX_PAGES` | 40 | Páginas escaneadas que se transcriben como máximo en un documento; las demás quedan como vista e incidencia. Debe ser mayor que 0 con el OCR activo. Además, el OCR no empieza otra página cuando la conversión ha consumido dos tercios de `OKF_CONVERSION_TIMEOUT_S` en tiempo o de `OKF_MAX_CPU_S` en CPU (medida desde su comienzo, no la del proceso entero): las restantes quedan igual, para que la conversión entregue un bundle `partial` en vez de fallar. |
| `OKF_OCR_MAX_IMAGES` | 300 | Imágenes de contenido cuyo texto se transcribe como máximo en un documento PDF (capturas, diagramas; especificación, §5); las demás se adjuntan sin transcribir y el informe lo declara. Rige el mismo presupuesto de dos tercios del plazo y de la CPU que `OKF_OCR_MAX_PAGES`. Debe ser mayor que 0 con el OCR activo. |
| `OKF_OCR_MEMORY_MB` | 512 con `OKF_OCR_MODEL=mobile`, 1536 con `server` | MB que se suman a `OKF_MAX_MEMORY_MB` (vigilancia de RSS y `RLIMIT_AS`) en la conversión de un PDF con el OCR activo; los demás formatos conservan su límite. Con el texto de las imágenes, un original de 346 páginas llega a 922 MB con un hilo ([OCR local](../decisiones/OCR_LOCAL.md)); cada hilo adicional suma la memoria de su motor. Con `server`, el pico medido en el contenedor es de 1,6 GB con un hilo y de 3,8 GB con 4 (entonces hay que declarar al menos 3072 con `OKF_MAX_MEMORY_MB=1500`). Declarado, rige para los dos modelos, y el worker avisa al arrancar si es menor que el valor por defecto del modelo elegido. |
| `OKF_REQUIRE_OCR_MODELS` | sin definir | Solo pruebas: su presencia hace fallar las pruebas del OCR si faltan los modelos, en vez de omitirlas. La CI la fija. |
| `OKF_MAX_IMAGE_PIXELS` | 33554432 | Píxeles máximos de una imagen que el conversor decodifica (imágenes PDF que no se copian como JPEG); una imagen mayor no se adjunta y se declara como pérdida. Las vistas PPTX aplican el presupuesto fijo del renderizador, que es el mismo valor, y declaran igual las imágenes omitidas. |
| `OKF_MAX_ACCESS_BYTES` | 16384 | Tamaño máximo, en bytes, del campo `access` de una subida; uno mayor, mal formado o repetido recibe `400`. |

**Valores fijos.** Algunos plazos internos y un límite no se configuran, porque ningún despliegue necesita ajustarlos y algunos deben coincidir entre la API y los workers: vigencia de la asignación, 60 s, renovada cada tercio; espera antes del primer reintento, 30 s, duplicada en cada intento con tope de una hora; antigüedad máxima del latido, 30 s, renovado cada 10 s; y 256 descriptores abiertos en el conversor (RLIMIT_NOFILE). Están en `Config::default` (`crates/okf-converter/src/worker.rs`); si un despliegue llega a necesitar otro valor, se vuelve a exponer como variable.

**Admisión.** La API comprueba la cola y el espacio libre antes de leer el archivo, y el tamaño mientras lo recibe. Los límites de los paquetes OOXML y de las imágenes se aplican en el proceso de conversión, que los recibe del worker; superar uno de los primeros es un fallo permanente.

**Límites duros y rutas (plan 2, C4).** El subcomando `convert` se ejecuta sin runtime
asíncrono y fija los límites antes de crear hilos o leer el documento: `RLIMIT_AS`
solo en Linux (memoria virtual, con margen de 2 × RSS + 128 MiB), `RLIMIT_CPU`
(`OKF_MAX_CPU_S`, por defecto el plazo por los hilos; mínimo un segundo de CPU, un
segundo adicional de límite duro),
`RLIMIT_FSIZE`, `RLIMIT_NOFILE` y `RLIMIT_CORE=0`. Nunca eleva un límite duro
heredado. El padre mantiene el control de RSS y tiempo de pared cada 100 ms.
SIGXCPU, SIGXFSZ y un aborto con el diagnóstico de asignación de memoria rechazada
son fallos permanentes de recursos; otras señales siguen siendo transitorias.

En Linux, Landlock (ABI 3, con degradación explícita en kernels anteriores) permite
leer el original y leer/escribir solamente el directorio del intento. Permite además
leer los archivos de fuente configurados o de reserva, `/etc/localtime` y, con el OCR
activo, el directorio de sus modelos; no concede ejecución ni creación de enlaces o dispositivos.
El worker registra al arrancar si Landlock no está disponible; un error al imponer
una regla impide convertir. Los descriptores estándar heredados siguen abiertos. El descriptor del original se abre después de los rlimits y antes de restringir rutas, y se conserva durante la lectura; así no necesita reabrirlo después de la restricción. También se comprueba el tamaño del original al leerlo.
El supervisor accede a PostgreSQL por la red interna de Compose. El hijo aplica
seccomp para bloquear sockets y conexiones; Landlock restringe archivos. En macOS
no se aplican seccomp, Landlock ni RLIMIT_AS: la memoria se limita mediante la vigilancia de RSS.
El supervisor no confía en la respuesta del hijo para elegir qué publica: si la ruta
del bundle no es `bundle.zip` dentro del directorio del intento, el intento falla de
forma permanente sin publicar. Así un hijo comprometido no puede hacer que el
supervisor, que lee más rutas que él, copie otro archivo a `published/`.

Compose y la prueba de humo usan un volumen Linux para el almacén. En Docker
Desktop, el montaje de una carpeta del host produjo `Permission denied` al
escribir con Landlock activo; el volumen Linux pasó la misma conversión. No se
desactiva Landlock para admitir ese montaje.

La API y el worker comparten una imagen mínima sobre `scratch` (sin shell ni
gestor de paquetes), con el ejecutable, las tres bibliotecas del sistema que enlaza,
una fuente DejaVu y los certificados CA.
El UID 10001 se conserva para acceder a los volúmenes existentes; los nuevos se
inicializan con propietario 10001:10001. La compilación separa dependencias mediante
`cargo-chef`, conserva su capa en la caché de BuildKit/CI y elimina los símbolos del
binario. `OKF_BUILD_COMMIT` se aplica después de compilar las dependencias. Versiones,
límites de la caché y mediciones en [Compilación y empaquetado Docker](../decisiones/COMPILACION_DOCKER.md).

**Registro de cada intento.** Al terminar un intento, el worker escribe una línea con el trabajo, el intento, el formato, el resultado (`complete`, `partial`, `failed`, `transient_failure`, `lease_lost` o `interrupted`), la duración de la lectura, el ensamblado y la validación, la duración total y la memoria residente máxima. El proceso hijo devuelve su resultado como una línea JSON con las etapas, que mide el ensamblador común, y con su máximo de memoria (`getrusage` en Linux y macOS). Antes de aceptar el resultado, el worker comprueba también ese máximo y el tiempo total; así una conversión de menos de 100 ms que excede el límite no se publica. En XLSX y PDF las hojas y las páginas se leen mientras se ensamblan, de modo que su lectura cuenta como ensamblado. El registro no incluye contenido del documento.

**Asignación.** Si la renovación encuentra que el trabajo ya pertenece a otro intento, el worker termina el proceso hijo y abandona el suyo sin publicar. Antes de publicar bloquea la fila y confirma que sigue perteneciendo al intento; mantiene el bloqueo durante el renombrado y la actualización del estado. El registro final solo se escribe para el intento vigente.

El supervisor drena stdout y stderr del hijo mientras convierte y conserva solo los últimos 64 KiB de cada flujo. Así los mensajes repetidos de las bibliotecas no acumulan memoria sin límite ni se guardan enteros como error del trabajo; se conserva el diagnóstico final. Este límite es fijo y no cambia el contenido del bundle.

**Reintentos clasificados.** Un fallo permanente termina en `failed` en el primer intento: archivo inválido o dañado, límite de tamaño, diapositivas, bloques, celdas, páginas, memoria o tiempo superado, PDF protegido con contraseña, bundle que no supera la validación, o pánico del conversor. El subcomando `convert` instala un gancho que escribe el mensaje y la ubicación en stderr y sale con el código 5; el error del trabajo lo identifica como «defecto del conversor» y conserva ese diagnóstico. Un fallo transitorio vuelve a `queued` con espera creciente mientras queden intentos: errores del sistema de archivos (disco lleno, permisos, original inaccesible), un proceso hijo que termina por señal o código desconocido o un worker terminado abruptamente cuya asignación vence. Al agotar los intentos, el trabajo termina en `failed` y el error indica cuántos se hicieron.

**Reconciliación al arrancar.** Antes de reclamar trabajos, el worker:

- elimina las publicaciones a medio hacer (`published/.<id>.tmp`);
- completa el registro de los trabajos cuyo bundle llegó a publicarse antes de una interrupción, si el bundle supera la validación, y descarta el bundle si no la supera;
- reencola los trabajos terminados cuyo bundle publicado ya no existe;
- borra los directorios de intentos de trabajos terminados o desconocidos;
- borra los originales sin trabajo registrado que llevan más de una hora sin modificarse. La API escribe el original antes de registrar el trabajo, así que una caída entre ambos pasos lo deja huérfano; la hora de gracia evita borrar una subida que otra instancia de la API sigue recibiendo.

La recuperación de asignaciones vencidas aplica las mismas reglas cada vez que el worker reclama un trabajo.

**Validación antes de publicar.** Además de la conformidad OKF y de los enlaces internos, el validador comprueba en todos los formatos:

- que cada `source_spans` cite una fuente declarada en `sources`;
- que cada marcador `<!-- okf-source-span: ID -->` resuelva a un `source_spans[].id` del mismo concepto y vaya seguido del bloque al que corresponde;
- que cada archivo de `assets/` esté enlazado desde algún concepto;
- que el SHA-256 del informe y de `documento.md` coincida con `references/original.<extensión>`;
- que los índices reservados distintos del raíz no lleven frontmatter.

Y según el formato del original:

- **PPTX:** un concepto por diapositiva del original, con su `slide_index` y `slide_id` en el orden de la presentación y su vista enlazada; ambos índices enumeran las diapositivas en ese orden.
- **DOCX:** los conceptos de `contenido/` reparten los bloques del original en tramos `docx_blocks` contiguos desde 1 hasta el último; cada localizador de bloque cae dentro del tramo de su concepto; `documento.md` localiza todos los bloques; ambos índices enumeran los conceptos en orden.
- **XLSX:** un concepto por hoja del original, incluidas las ocultas, con su nombre exacto y su `sheet_index` en el orden del libro; los conceptos de región pertenecen a su hoja; el localizador `hoja` coincide con el rango que ocupan las celdas con contenido, ningún otro rango sale de él y cada celda con contenido cae en alguna región; el CSV de cada región grande tiene tantas filas como su rango; ambos índices enumeran las hojas y sus regiones en orden.
- **PDF:** los conceptos de `contenido/` siguen el orden de las páginas (cada uno empieza en la página en la que termina el anterior o en la siguiente) y, con el título de `documento.md`, cubren todas las páginas del original; cada localizador `pdf_pages` cae dentro del tramo de su concepto; en un concepto de varias páginas cada bloque lleva un marcador y todo localizador se usa; `documento.md` localiza todas las páginas y `page_labels` solo tiene páginas físicas existentes con una etiqueta no vacía; ambos índices enumeran los conceptos en orden.

### Frontera del proceso de conversión (plan 2, C3 y C4)

El worker separa dos papeles en dos procesos. El **supervisor** (el proceso `worker`)
accede a PostgreSQL y a todo el almacén, pero nunca abre un documento. El **hijo**
(`okf-microservice convert`) abre el documento y no accede a nada más. Esta sección
reúne en una vista las reglas de «Conversión aislada», «Límites duros y rutas» y
«Reintentos clasificados».

```mermaid
flowchart TB
    subgraph SUP["Supervisor: proceso worker"]
        R["Reclama el trabajo<br/>y renueva la asignación"]
        V["Vigila RSS y tiempo<br/>cada 100 ms"]
        P["Comprueba ruta, memoria, tiempo<br/>y asignación, y publica"]
    end
    subgraph HIJO["Hijo: okf-microservice convert"]
        H0["0. Gancho de pánico"] --> H1["1. rlimits"]
        H1 --> H2["2. Abre el original"]
        H2 --> H3["3. Landlock"]
        H3 --> H4["4. seccomp"]
        H4 --> H5["5. Convierte, valida<br/>y escribe bundle.zip"]
    end
    DB[("PostgreSQL")]
    PUB[("published/")]
    R -- "argumentos, entorno mínimo<br/>y access.json" --> H0
    H5 -- "una línea JSON por stdout,<br/>o código de salida y stderr" --> P
    V -. "termina el proceso<br/>si supera un límite" .-> HIJO
    R <--> DB
    P --> DB
    P --> PUB
    HIJO -. "sin sockets: EPERM" .-x DB
```

**Qué cruza la frontera.** Nada más que lo que muestra la tabla; el hijo no recibe ni
devuelve nada por otro canal.

| Sentido | Qué | Cómo |
| --- | --- | --- |
| Supervisor → hijo | Ruta del original, carpeta del intento, nombre del archivo y, si existe, la clave del documento | Argumentos (`--document-key=<clave>`) |
| Supervisor → hijo | Límites y opciones del OCR | Entorno vaciado (`env_clear`) con solo `PATH`, `TMPDIR`, `TMP`, `TEMP`, `OKF_FONT_PATH`, `RUST_LOG` y las variables `OKF_*` de límites y OCR. No recibe `OKF_DATABASE_URL` ni carga `.env`. |
| Supervisor → hijo | Permisos recibidos (`access`) | Archivo `access.json` en la carpeta del intento (`--access-file`), no en los argumentos, que cualquier usuario del sistema ve |
| Hijo → supervisor | Resultado: identidad, `conversion_id`, estado, etapas y memoria máxima | Una línea JSON por stdout; stdin es `/dev/null` |
| Hijo → supervisor | Fallo | Código de salida (5 para un pánico, C3) y stderr; se conservan los últimos 64 KiB de cada flujo |
| Hijo → supervisor | Bundle | `bundle.zip` dentro de la carpeta del intento; otra ruta es un fallo permanente |

**Orden de las capas en el hijo** (`crates/okf-converter/src/isolation.rs`, `crates/okf-converter/src/worker.rs`). Cada una se
instala antes de la siguiente y antes de leer el documento:

0. **Gancho de pánico:** un pánico escribe su mensaje en stderr y sale con el código 5,
   que el supervisor clasifica como fallo permanente («defecto del conversor»).
1. **rlimits**, antes de crear hilos: `RLIMIT_AS` (solo Linux), `RLIMIT_CPU`,
   `RLIMIT_FSIZE`, `RLIMIT_NOFILE` y `RLIMIT_CORE=0`. Nunca elevan un límite heredado.
2. **Apertura del original:** el descriptor se conserva, así que no hace falta
   reabrirlo después de restringir las rutas.
3. **Landlock** (Linux): lectura del original, de las fuentes, de `/etc/localtime` y,
   con el OCR activo, de sus modelos; lectura y escritura solo en la carpeta del
   intento. No concede ejecución ni creación de enlaces o dispositivos.
4. **seccomp** (Linux), con `PR_SET_NO_NEW_PRIVS`: `socket`, `socketpair`, `connect`,
   `ptrace` e `io_uring_setup` devuelven `EPERM`, y una llamada de otra arquitectura
   termina el proceso. Lo heredan todos los hilos. Si no puede instalarse, la
   conversión falla en vez de seguir sin él.

La validación del bundle (conformidad OKF e integridad editorial) se ejecuta dentro del
hijo, al cerrar el bundle (`crates/okf-converter/src/output.rs`), y su duración forma parte del resultado. El
supervisor, por su parte, vigila RSS y tiempo de pared cada 100 ms y termina al hijo si
supera un límite; al recibir el resultado comprueba la memoria máxima y el tiempo que
informa el hijo, la ruta del bundle y que el trabajo siga asignado a su intento, y
publica de forma atómica con la fila del trabajo bloqueada. Solo vuelve a validar el
bundle al reconciliar una publicación interrumpida.

**Por qué el hijo no tiene red ni credenciales.** Los documentos son datos no
confiables (§4). El hijo los procesa con analizadores complejos, en buena parte
externos al proyecto: `pdf_oxide`, los lectores OOXML, los decodificadores de imagen,
el renderizador PPTX y el motor ONNX del OCR. El fuzzing ya encontró un pánico en
`pdf_oxide` ([Fuzzing](../decisiones/FUZZING.md)). El diseño supone que un archivo
malicioso puede llegar a controlar el hijo y limita lo que podría hacer entonces:

- sin sockets, no puede enviar el documento fuera, descargar código ni conectarse a
  PostgreSQL, que el supervisor sí alcanza por la red interna;
- sin el entorno del servicio, no conoce la URL ni las credenciales de la base;
- con Landlock, no lee otros originales ni bundles publicados, ni escribe fuera de su
  intento;
- con los rlimits y la vigilancia, no agota la memoria, la CPU, el disco ni los
  descriptores del nodo;
- el supervisor no confía en la ruta que devuelve: un hijo comprometido no puede hacer
  que publique otro archivo.

Queda un límite: como la validación del camino normal se ejecuta dentro del hijo, un
hijo comprometido podría entregar en su carpeta un `bundle.zip` que no cumpla el perfil,
y el supervisor lo publicaría. El daño se limita al bundle de ese trabajo y no alcanza
a otros trabajos ni al servicio, pero sí llega a quien consuma ese bundle. Validarlo
también en el supervisor, antes de publicar, cerraría este hueco.

La conversión no necesita la red: las fuentes y los modelos del OCR van en la imagen, y
las URI se resuelven sin consultarla (I5). Quitarla no resta ninguna función. La
consecuencia para el diseño es que una etapa que necesite red o credenciales, como la
llamada a un servicio externo, no puede ejecutarse en el hijo: va en otro proceso que
trabaje sobre el bundle ya publicado y validado.

**Plataformas.** El aislamiento completo solo existe en Linux, que es donde se ejecuta
la imagen Docker. macOS sirve para desarrollar, no para convertir documentos no
confiables.

| Capa | Linux (imagen Docker) | macOS |
| --- | --- | --- |
| Gancho de pánico, `RLIMIT_CPU`, `RLIMIT_FSIZE`, `RLIMIT_NOFILE`, `RLIMIT_CORE` | Sí | Sí |
| `RLIMIT_AS` | Sí | No |
| Landlock | Sí (ABI 3, con degradación; si no está disponible se registra al arrancar) | No |
| seccomp | Sí; si no se instala, la conversión falla | No |
| Vigilancia de RSS y tiempo por el supervisor | Sí | Sí |
| Entorno vaciado y comprobación de la ruta del bundle | Sí | Sí |

### Identidad de cada conversión (plan 2, C9)

`documento.md`, el informe y `GET /jobs/{id}` incluyen `converter_version`,
`converter_commit` y `profile_version`; `GET /jobs/{id}` devuelve además el
`conversion_id` del bundle publicado (plan 3, I1), o `null` antes de publicar. Al reclamar se registra la versión que va a
convertir, incluso si falla; al publicar se conserva la identidad informada por el
hijo. La recuperación de una publicación interrumpida recupera la identidad del
bundle, no la del worker que reconcilia. Un trabajo aún no intentado o histórico sin
metadatos devuelve `null`. Las migraciones PostgreSQL están embebidas; los registros SQLite anteriores no se importan.

`crates/okf-converter/build.rs` obtiene el SHA de Git al compilar o usa `OKF_BUILD_COMMIT`. Un árbol fuente
sin Git ni ese argumento registra `unknown`; no inventa un commit. Los golden fijan
solo ese campo variable como `<commit>` y siguen comparando paquete y perfil.

### Configuración de cada conversión (plan 3, I3)

`crates/okf-converter/src/settings.rs` reúne, por formato, los parámetros que cambian el contenido del
bundle y el ensamblador los escribe en `documento.md` y en el informe como
`conversion_settings`, con su huella `settings_sha256` (especificación, §2). En PDF son
`OKF_MAX_IMAGE_PIXELS` y, con `OKF_OCR_ENABLED=true`, `OKF_OCR_MAX_PAGES`, `OKF_OCR_MAX_IMAGES`,
`OKF_CONVERSION_TIMEOUT_S` y la huella de los tres archivos del modelo elegido con
`OKF_OCR_MODEL` en `OKF_OCR_MODELS_DIR`, que el proceso hijo lee en cada conversión de
un PDF; la de servidor se distingue por la huella de su detección. En PPTX es la huella de la fuente de
las vistas (`OKF_FONT_PATH` o la fuente del sistema encontrada). Las demás variables
solo limitan o rechazan el trabajo, o no afectan al conversor, y no entran.

La huella se calcula sobre el frontmatter ya escrito y leído, con la misma función que
usa el validador, que la recalcula, comprueba las claves de cada formato y exige que
documento e informe coincidan. Una conversión PDF en la que el OCR agotó su plazo
declara `reproducible: false`. Los golden, que convierten con la configuración por
defecto, fijan la huella de la fuente PPTX como `<fuente>` y la de su configuración como
`<huella>`, porque la fuente depende del sistema, como los píxeles de las vistas.

### Identificadores de la conversión y de sus unidades (plan 3, I1)

`crates/okf-converter/src/identity.rs` calcula `conversion_id` a partir del perfil, la huella de la
configuración y la del original (especificación, §2). El escritor del bundle
(`BundleWriter`, en `crates/okf-converter/src/output.rs`) lo recibe al crearse y añade a cada concepto su
`unit_id` detrás de `type`; ningún adaptador lo escribe. El informe, que no pasa por el
escritor de conceptos, lo añade en el ensamblador. El validador recalcula
`conversion_id` con la huella real del original incluido y comprueba el `unit_id` de
cada concepto; los bundles anteriores al perfil 1.4.0 no lo llevan.

```mermaid
flowchart LR
    O["Bytes del original"] --> S1["source_sha256"]
    CFG["conversion_settings<br/>en JSON canónico"] --> S2["settings_sha256"]
    PV["profile_version"] --> CID
    S1 --> CID["conversion_id<br/>SHA-256 de {profile_version,<br/>settings_sha256, source_sha256}"]
    S2 --> CID
    CID --> UID["unit_id<br/>conversion_id/ruta del concepto"]
    UID --> PAS["Pasaje<br/>unit_id + source_spans[].id"]
    JOB["job_id<br/>aleatorio, una ejecución"] -. "GET /jobs/{id} devuelve" .-> CID
    VER["converter_version<br/>converter_commit"] -. "se declaran, pero<br/>no entran en el cálculo" .-> CID
```

Los identificadores dependen solo del contenido: cualquiera puede recalcularlos a partir
del bundle, y el RAG los usa como clave estable de cada fragmento sin componerla con
reglas propias (plan 3, I1).

| Identificador | Qué identifica | Cambia si | No cambia si |
| --- | --- | --- | --- |
| `job_id` | Una subida y su ejecución en el servicio | Se sube de nuevo, aunque sea el mismo archivo | — |
| `source_sha256` | Los bytes del original | Cambia un solo byte | Se renombra el archivo |
| `settings_sha256` | La configuración que cambia el contenido del bundle (I3) | Cambia el OCR, sus modelos, `OKF_MAX_IMAGE_PIXELS` o la fuente de las vistas PPTX | Cambian límites que solo rechazan trabajo (memoria, tamaño, plazos fuera del OCR) |
| `conversion_id` | El resultado de convertir ese original con ese perfil y esa configuración | Cambia cualquiera de los tres anteriores | Cambia la versión o el commit del conversor sin cambiar una regla del perfil |
| `unit_id` | Un concepto del bundle | Cambia `conversion_id` o la ruta del concepto | — |

Dos subidas del mismo archivo con la misma configuración tienen distinto `job_id` y el
mismo `conversion_id`. La excepción es `reproducible: false` (I3): si el OCR agotó su
plazo, la misma configuración puede dar otro contenido con el mismo identificador, y el
bundle lo declara.

El hijo devuelve `conversion_id` con su resultado, el worker lo guarda en la columna
`conversion_id` de `jobs` (migración `0002`) al publicar, lo borra al reclamar un nuevo
intento y lo recupera del informe al reconciliar una publicación interrumpida. En los
golden de PPTX, `conversion_id` depende de la fuente de las vistas y se sustituye por
`<conversión>` en todo el bundle, también dentro de los `unit_id`.

### Clave del documento (plan 3, I2)

La API acepta `document_key` como campo del formulario, antes o después del archivo. Si
llega antes y no es admitida, se rechaza sin escribir el original; si llega después, se
borra lo escrito. La clave se guarda en la columna `document_key` de `jobs` (migración
`0003`) y el worker la pasa al hijo como
`--document-key=<clave>`: con `=`, una clave que empieza por `-` no se lee como otra
opción. El hijo la vuelve a comprobar y el ensamblador la escribe en `documento.md` y
en el informe a través de `Source` (`crates/okf-converter/src/identity.rs`), que acompaña a la huella del
original en los adaptadores. La clave no se escribe en el registro de diagnóstico ni en
las métricas; sí aparece en los argumentos del proceso hijo mientras convierte.

`GET /jobs?document_key=…` lista los trabajos de una clave en orden de llegada, que da
la columna `arrival` (migración `0004`, una secuencia de PostgreSQL, indexada con la
clave): `created_at` tiene resolución de segundos y el identificador es aleatorio, así
que no ordenan dos subidas del mismo segundo. El servicio no marca ninguna versión como
vigente: el consumidor compara las huellas y decide. La consulta usa la función `query`
de Axum, que añade `serde_urlencoded`.

### Relaciones entre conceptos (plan 3, I4)

`BundleWriter` (`crates/okf-converter/src/output.rs`) añade `parent`, `previous` y `next` a cada concepto de
`contenido/`; ningún adaptador los escribe. Los adaptadores le entregan los conceptos en
orden de lectura, con `concept` (hijos de `documento.md`) o `concept_in` (hijos de otro
concepto: las regiones grandes de XLSX, que se escriben antes que su hoja). El escritor
retiene el último concepto de cada padre hasta que llega su siguiente hermano, que da
su `next`, o hasta cerrar el bundle; así conserva el ensamblado en streaming con un solo
concepto pendiente por padre.

`crates/okf-bundle/src/relations.rs` comprueba las relaciones después de las reglas de cada formato, para
que un índice desordenado se explique con el mensaje propio del formato: rutas a
conceptos del bundle con el mismo `parent`, reciprocidad, una sola cadena sin ciclos
por padre, descendencia de `documento.md` y recorrido en profundidad igual al orden de
`contenido/index.md`. Los bundles anteriores al perfil 1.6.0 no se comprueban.

### Referencias internas y externas (plan 3, I5)

Los lectores entregan cada referencia interna con su destino original (marcador DOCX,
página PDF) y el adaptador la escribe como enlace pendiente: el destino y el texto entre
caracteres de control que XML no admite (`pending_link` en `crates/okf-converter/src/bundle.rs`), de modo que
no pueden venir del original. Al terminar cada concepto, cuando ya se sabe qué concepto
contiene cada bloque o página, `resolve_links` los sustituye por el enlace o por el texto
con la marca de referencia no resuelta. PPTX y XLSX conocen sus destinos al leer y
escriben la marca directamente.

- **DOCX:** el lector anota el bloque de cada `w:bookmarkStart` del cuerpo (los que
  están entre bloques señalan el siguiente). Los enlaces internos cuentan con el bloque
  en que aparecen, para ubicar los que no se resuelven; los de notas, comentarios,
  encabezados y pies se agrupan aparte. El recuento «Enlaces» del informe sigue contando
  solo los externos: los internos de una tabla de contenido resumida no llegan al texto.
- **PDF:** `read.rs` lee las anotaciones de enlace de cada página. Una URI con esquema se conserva; una sin esquema se marca como no resuelta, porque su ruta no pertenece al ZIP;
  un destino explícito o con nombre (`resolve_named_destination` de `pdf_oxide`) da la
  página. Cada carácter cuyo centro cae en el rectángulo, con un punto de margen, recibe
  el destino. El comienzo de una palabra que el rectángulo alcanza tras cubrir entera la
  anterior se excluye, porque algunos productores alargan el rectángulo. Los tramos
  (`Run`) conservan el enlace como el énfasis.
- **PPTX:** un destino dentro de `ppt/slides/` que no es una diapositiva existente es una
  referencia sin destino. Los demás destinos externos sin esquema web se conservan como
  texto, como antes.
- **XLSX:** una ubicación del libro que no es una hoja existente (hoja ausente o nombre
  definido) es una referencia sin destino, declarada por hoja.

`BundleWriter` reúne los destinos con esquema de URI de cada concepto y `finish` añade al
informe la sección «Referencias externas» antes de las incidencias. El validador
rechaza un enlace pendiente que siga en un concepto y un concepto con la marca si el
informe no declara ninguna referencia «sin destino». `local_target` trata como externo
todo destino con esquema de URI, para que `file:` o `doi:` no pasen por rutas del bundle.

El inventario y el validador de enlaces omiten los bloques cercados con acentos graves o virgulillas y los tramos de código inline: una llamada como `funcs[0](argumento)` es texto literal. Las cercas cierran con el mismo carácter y al menos la longitud de la apertura.

Antes de ordenar columnas, `join_margin_headings` reúne la numeración lateral con la primera línea del título alineado si el texto completo (hasta cuatro renglones) coincide con el marcador en su página de destino. La caja conserva el margen original del número y las líneas continuadas mantienen sus coordenadas. `variable_furniture` separa las cabeceras o pies alineados con folios confirmados y con un puesto tipográfico que reaparece en tres páginas; admite letra entre dos tercios y el 125 % del tamaño del folio, para conservar también prefijos en versalitas. Los fragmentos se reúnen por fila y cada texto se registra en `documento.md` con todas sus páginas. El informe declara ambas operaciones. Las condiciones completas figuran en el perfil 1.13.0.

Antes de buscar los marcadores PDF se reúnen hasta cuatro párrafos contiguos de una misma página si reproducen exactamente su título. En su página de destino también se reconoce el texto exacto sin el prefijo numérico del marcador, conservando el número impreso donde lo leyó la maquetación. No se rebaja el mínimo de cuatro quintos de marcadores encontrados. Para PDF mayores de 16 MiB, la lectura de texto reutiliza fuentes y objetos en grupos de ocho páginas y libera la caché anterior antes de abrir el siguiente; la codificación de imágenes y el renderizado conservan la reapertura por página, solo si hay recursos nuevos o una vista que generar. El tamaño del grupo no cambia el contrato ni añade un parámetro al bundle. La [prueba de PDF largo](../decisiones/PRUEBAS_PDF_REALES.md) registra calidad, latencia y carga.
Desde el perfil 1.15.0, la lectura reconoce también como OCR previo el texto exclusivamente invisible (`3 Tr`) en el flujo principal de una página con imagen grande. Analiza operadores reales, respeta `q`/`Q` y comentarios y comprueba los Form XObjects que envuelven las imágenes (sin texto en ellos, menos de ocho niveles y hasta 64 recursos); descarta esta inferencia ante texto en esos Forms, recursos que no puede comprobar o imágenes inline; no basta encontrar la cadena «3 Tr». No vuelve a transcribir esa capa: conserva su texto, sus borradores y una vista por página con las reglas existentes. Véase la [tercera prueba real](../decisiones/PRUEBAS_PDF_REALES.md#tercer-pdf-real-575-páginas-con-ocr-previo-perfil-1150).

El perfil 1.16.0 añade `crates/okf-converter/src/pdf/code.rs` para los listados numerados de páginas con OCR previo. Durante la lectura se retienen sus glifos hasta disponer de la vista; se liberan tras procesar cada página. El detector exige fondo claro coloreado uniforme, ancho mínimo del 30 % de la página, margen numérico alineado y fuente de hasta 10 puntos o inferior al 85 % de la prosa de referencia. También admite la letra OCR `l` como señal de margen, conservándola literalmente en el texto. Agrupa renglones por sus bases, conserva números y caracteres, y estima la sangría por el comienzo de la tinta en la imagen; las cercas no afirman que el programa sea ejecutable. El informe cuenta las regiones recuperadas. Este paso no carga modelos OCR ni sustituye la capa de texto existente, y conserva las vistas como evidencia.

Antes de interpretar el esquema, solo se reúnen marcadores consecutivos de igual profundidad y destino cuando el primero tiene prefijo de capítulo decimal «N - título» (componentes menores de 100) y su concatenación coincide con un párrafo de esa página. El requisito numérico evita reunir encabezados independientes de presentaciones. Un título de una línea en negrita puede recuperar la posición de sus asteriscos del marcador si coinciden todas las letras, demás signos y cantidad de asteriscos en una única ubicación de la página. El informe conserva el recuento de entradas originales, aunque se agrupen sus fragmentos.

Las URI sin esquema se contrastan con las anotaciones HTTP(S) del mismo documento: dominio sin distinguir mayúsculas ni `www.`, ruta exacta y raíz con o sin barra final. Solo un destino inequívoco permite resolverlas. No se consulta la red ni se añade un protocolo por conjetura; las direcciones sin esa evidencia siguen declaradas como referencias no resueltas.



`layout::reading_order` detecta bandas de tres filas con tres o más celdas alineadas antes de aplicar cortes de columnas; el resto conserva el recorrido habitual de artículos a dos columnas. Los anclajes tabulares exigen canales de anchura comparable (el mayor no supera tres veces el menor), para no incorporar una columna narrativa vecina a una tabla de abreviaturas. Sus dos filas iniciales dejan al menos 0,6 tamaños de letra entre cajas; así los renglones seguidos de tarjetas alineadas conservan su lectura por columnas. `table_columns` fija límites por el inicio de la columna siguiente a partir de dos filas compatibles y `table` asigna continuaciones a esos límites, sin unir columnas por la envolvente de todas las filas. Las bandas tabulares se marcan antes de agrupar código; las filas altas y las continuaciones de la primera columna se distinguen por sus espacios verticales. Las líneas monoespaciadas fuera de esas bandas se agrupan antes del corte de prosa; `CodePosition` conserva sangría, líneas vacías y continuación editorial por línea. Las notas laterales se ordenan aparte. `continue_code` reúne páginas adyacentes y une sus cajas originales, sin cambiar las coordenadas físicas al normalizar los márgenes. `markdown_blocks` impide que las líneas vacías de un listado se confundan con bloques sin procedencia. Los límites defensivos del escritor son 256 espacios de sangría y ocho líneas vacías consecutivas. Las condiciones de salida y sus observaciones se fijan en el perfil 1.12.0 (§5 de la especificación).

Las exportaciones PDF apaisadas con marcadores de diapositiva se detectan antes de la maquetación (perfil 1.14.0). `take_slide_title` reúne los títulos por geometría y `slide_outline` divide por página física y recupera los espacios del marcador solo por coincidencia normalizada completa sin espacios; el formato de un campo de formulario no puede crear por sí solo otra sección. `read::lateral_links` y `sidebar_text` reconstruyen las pestañas recurrentes y sus destinos en un inventario, excluyéndolas del flujo. Las anotaciones GoTo se resuelven desde el objeto Page mediante sus padres y los recuentos de hermanos, con comprobación de identidad y límites de recorrido; se evita la aproximación por identificador de objeto del lector de anotaciones.

`read::rulings` extrae separadores rectos y `small_controls` posiciones de controles. `layout::slide_blocks` fija filas y columnas con esas evidencias, conserva continuaciones y rótulos de columnas de respuesta, y expande etiquetas de la primera columna combinada cuando una regla parcial lo indica. El resto se lee como prosa, sin inferir tablas en los diagramas. `Kind::View` localiza y enlaza la vista de cada diapositiva desde su concepto; `read::render_png` conserva los gráficos vectoriales con el renderizador ya incluido, sin dependencia nueva. Las vistas fallidas siguen la vía de pérdidas existente. Las reglas y umbrales completos están en la especificación, §5. Los PDF que no cumplen la detección siguen la maquetación anterior; la [evaluación conjunta](../decisiones/PRUEBAS_PDF_REALES.md) contrasta ambas rutas.

### Coordenadas PDF y formas PPTX (plan 3, I6)

Cada unidad PDF guarda su caja en cada página al crearse, a partir del rectángulo que
la maquetación da a su bloque. Una imagen flotante usa el suyo, una nota de página la
página entera y el texto girado su línea. Un párrafo que continúa en otra columna o
página une las cajas. Al dividir un párrafo por el título de un marcador, cada parte
toma la caja de sus líneas si el párrafo ocupa una sola página; si cruza páginas, las
dos conservan la del párrafo entero. `Render::marker` escribe el marcador `u-N` de
cada bloque, recorta las cajas a la página y las escribe con dos decimales
(`Yaml::Decimal`). Medida con pdfium sobre un párrafo de `articulo_columnas`, la caja
difiere 0,41 pt como máximo de la tinta de sus caracteres y 0,61 pt de su caja
tipográfica.

Desde el perfil 1.17.0, `Render::concept` devuelve los localizadores de bloque aparte
del frontmatter y `BundleWriter::block_spans` (`crates/okf-converter/src/output.rs`) los escribe en
`contenido/<concepto>.spans.json`, un localizador por línea, y añade `block_spans` al
frontmatter detrás de `source_spans`. `bundle::concept_spans` reúne los del frontmatter
y los del archivo para el validador común y para `pdf::validate`: exige que el archivo
sea el del concepto, que nombre al concepto y que no haya archivos de localizadores sin
concepto ni identificadores repetidos.

En PPTX, `parse_part` guarda junto a cada bloque su origen (`Origin`): el `id` del
último `cNvPr` leído y el rectángulo de la forma, con las transformaciones de grupo. Los
elementos (`Item`) que salen de un bloque heredan su origen. `markdown_slide` escribe un
localizador `pptx_shape` por forma y su marcador antes del primer elemento, cerrando la
lista anterior. El título de la diapositiva, que va al frontmatter, no lleva marcador.
Desde el perfil 1.24.0 `markdown_slide` devuelve los localizadores de forma aparte del
frontmatter, que conserva solo el `pptx_slide`, y `build_bundle` los escribe con
`BundleWriter::block_spans` en `contenido/slide-NNN.spans.json`, como PDF; una diapositiva
sin formas con contenido no lleva el archivo. `pptx::validate` lee los localizadores con
`bundle::concept_spans`, de modo que valida igual un bundle anterior al 1.24.0 (formas en
el frontmatter) y uno nuevo.

En DOCX, desde el 1.24.0, `Render::concept` devuelve igualmente los localizadores de bloque
(`b-<desde>-<hasta>`, uno por marcador del cuerpo) aparte del frontmatter, que conserva
solo el de la sección, y `build_bundle` los escribe con `BundleWriter::block_spans`.
`docx::validate` los reúne con `bundle::concept_spans` y mantiene la comprobación de que
cada uno cae dentro de su sección.

En XLSX, desde el 1.24.0, el frontmatter de la hoja conserva `hoja` y el de una región
grande conserva `region`; las regiones en línea (`r-<k>`, que `sheet_cells` acumula en
`blocks`) y la muestra (`muestra`) se escriben con `BundleWriter::block_spans` en
`contenido/hoja-NNN.spans.json` y `contenido/hoja-NNN-region-KK.spans.json`. `xlsx::validate`
reúne unos y otros con `bundle::concept_spans` y aplica las mismas reglas: el rango `hoja`
delimita la hoja, ningún otro sale de él y `region` fija las filas del CSV. `documento.md`
conserva sus `hoja-<n>`.

`pdf::validate` comprueba que cada caja esté en una página de su localizador, una por
página, y dentro de la página con medio punto de margen. `pptx::validate` comprueba
que cada localizador de forma sea de su diapositiva, se llame `f-<id>`, tenga un `id`
único y un tamaño no negativo. No exige que la forma esté dentro de la diapositiva,
porque puede salirse.

### Texto generado por el conversor (plan 3, I8)

Las notas del conversor pasan por `generated_note` (`crates/okf-converter/src/output.rs`), que antepone
`<!-- okf-generated -->` con la sangría de la nota, para no romper una lista, o se
escriben con la constante `GENERATED` cuando forman parte de una plantilla, como el
resumen de cada hoja XLSX o la nota de una página PDF que sigue a su vista. Una nota
que incluye texto del original, como el texto alternativo de una imagen ausente en
DOCX, no se marca. El validador común exige que cada marcador vaya seguido de un
bloque. El validador PDF reconoce las notas iniciales de un concepto por lo que sigue al
marcador. La prueba `removing_generated_notes_loses_no_original_words`
(`crates/okf-converter/src/coverage.rs`) quita cada marcador y su bloque de los 32 ejemplos y comprueba que
la cobertura frente a la referencia independiente no cambia.

### Permisos recibidos (plan 3, I7)

La API acepta `access`, un JSON opaco de hasta `OKF_MAX_ACCESS_BYTES`, como campo del
formulario. Se guarda tal como llega en la columna `access` de `jobs` (migración `0005`)
y la consulta de estado lo devuelve como cadena. El worker no lo pasa en los argumentos
del hijo, que cualquier usuario del sistema ve: lo escribe en `access.json`, dentro del
directorio del intento, que Landlock deja leer al hijo, y le pasa `--access-file`. El hijo
lo vuelve a comprobar y el ensamblador lo copia en `documento.md` y en el informe a
través de `Source`. No se escribe en el registro de diagnóstico ni en las métricas.
El servicio no autentica ni aplica permisos: hacer respetar `access` en la descarga es
tarea del proxy que está delante y del consumidor.

Las restricciones del propio original se declaran como observación con
`restrictions_note` (`crates/okf-converter/src/bundle.rs`). En PDF, `read::restrictions` lee los permisos
(`/P`) de un documento cifrado que se abrió con la contraseña vacía. En DOCX, el lector
mira `w:documentProtection` aplicada y `w:writeProtection` de `word/settings.xml`. En
XLSX, `workbookProtection` del libro y, durante la lectura en streaming de cada hoja,
su `sheetProtection`.

### Esquema del frontmatter (plan 3, I9)

`crates/okf-converter/src/schema.rs` (solo pruebas) carga `docs/especificacion/perfil-<versión>.schema.json`
de la versión actual del perfil y valida con `jsonschema` el frontmatter, leído como
JSON, de cada `.md` con frontmatter de los 27 bundles de referencia, convertidos de
nuevo y no normalizados. Otra prueba comprueba que el esquema acepta los campos que
ningún ejemplo activa (OCR, `reproducible`, `document_key`, `access`) y que rechaza un
campo desconocido, otra versión del perfil, un campo con otro tipo y una caja con
coordenadas negativas. `jsonschema` es una dependencia de desarrollo: no llega al
binario ni a la imagen, ni al fuzzing.

### Validación independiente (plan 2, C10)

`okf-microservice validate <bundle.zip | directorio>` aplica el mismo validador de
conformidad OKF e integridad editorial del servicio, leyendo el original incluido en
`references/`. Devuelve código 0 si es válido y un código distinto de cero con el
motivo en stderr si falla. No necesita una base de datos ni la API.

Un directorio se copia a un ZIP temporal mediante `crates/okf-converter/src/output.rs`; se rechazan enlaces
simbólicos y archivos especiales. Un ZIP se lee sin extraerlo a disco; se rechazan
rutas inseguras o duplicadas, y se verifican tamaños reales y CRC antes de validar.
Aplican los límites `OKF_MAX_ZIP_*` y los rlimits de C4. El original privado contenido
en un bundle sigue siendo parte de este: el validador no lo publica ni lo transmite.

Los árboles golden guardan huellas de binarios, no sus bytes; la prueba reconstruye
los bundles desde los 32 ejemplos y valida tanto sus ZIP como sus directorios,
además de rechazar alteraciones. Se mantienen las pruebas editoriales específicas
por formato que usan la misma función de validación.

### Búsqueda de fallos (plan 2, C5)

La [campaña de fuzzing](../decisiones/FUZZING.md) ejercita los cuatro adaptadores como biblioteca con entrada en memoria y salida temporal. El servicio mantiene el aislamiento C3/C4; los objetivos instrumentados usan los presupuestos de libFuzzer para conservar los fallos. El flujo nocturno comparte la auditoría de dependencias y conserva casos y logs.

### Apagado ordenado (plan 2, C6)

SIGTERM o SIGINT hace que el worker deje de reclamar trabajos. Mantiene la vigilancia
y la renovación del intento activo durante `OKF_SHUTDOWN_GRACE_S`: si termina, lo
publica; si vence la gracia, mata y recoge al hijo, limpia su carpeta y devuelve el
trabajo a `queued`, descontando el intento interrumpido y sin espera de reintento.
La limpieza y el cambio de estado se coordinan en una transacción para que otro
worker pueda reutilizar el mismo número de intento sin perder sus archivos.
Una reserva que ya pertenece a otro intento nunca se modifica.

`compose.yaml` concede 35 s antes de SIGKILL, por encima de los 30 s de gracia por defecto; si se aumenta `OKF_SHUTDOWN_GRACE_S`, debe aumentarse también el plazo del contenedor.

La API usa el apagado ordenado de Axum: deja de aceptar conexiones nuevas y termina
las peticiones en curso. Una terminación forzada (SIGKILL, caída del host) sigue
requiriendo la recuperación de asignaciones vencidas.

### Salud y métricas (plan 2, C7)

`GET /health` devuelve JSON y `200` solo si PostgreSQL responde, se cumple
`OKF_MIN_FREE_MB` (0 desactiva ese control) y existe un worker con latido de antigüedad
no mayor que 30 s. En caso contrario devuelve `503` e indica qué
comprobación falló. Cada worker escribe un latido con identidad propia, incluso
mientras convierte o está ocioso; lo retira al salir ordenadamente. Si muere, el
latido envejece. Con varios workers basta uno reciente. No se considera saludable
una instalación sin worker activo.

`GET /metrics` devuelve texto Prometheus (`text/plain; version=0.0.4`) sin dependencias
nuevas. Las etiquetas son estados, formatos y etapas definidos por el servicio,
nunca identificadores ni contenido de documentos:

| Métrica | Significado |
| --- | --- |
| `okf_jobs{status}` | Trabajos actuales por estado (gauge). |
| `okf_conversions_total{format,result}` | Intentos observados por resultado, incluidos fallos e interrupciones (counter). |
| `okf_conversion_duration_seconds{format}` | Suma y número de duraciones totales, incluidos fallos (summary sin cuantiles). |
| `okf_conversion_stage_seconds{format,stage}` | Suma y número de duraciones de lectura, ensamblado y validación de conversiones `complete`/`partial`. |
| `okf_conversion_peak_memory_bytes{format}` | Mayor pico residente observado desde que se recopilan métricas (gauge histórico). |
| `okf_retries_total{format}` | Intentos observados con número mayor que uno, salvo interrupción por apagado o pérdida de asignación. |

Los acumulados se actualizan atómicamente en PostgreSQL y sobreviven a reinicios; parten
de cero al introducir C7 y no reconstruyen intentos históricos. Una caída antes de
registrar el resultado puede dejar ese intento fuera de las métricas. Si falla su
persistencia se registra el error y se mantiene el flujo de publicación; el estado
del trabajo sigue siendo el registro operativo. Los tiempos son los mismos del
registro R5. Las futuras eliminaciones de archivos no reinician los contadores.

### Retención (plan 2, C8)

La política por defecto conserva originales y bundles indefinidamente. Si
`OKF_RETENTION_DAYS` es positivo, el worker ejecuta la limpieza al arrancar (antes de
reconciliar publicaciones) y cada hora. Solo son elegibles `complete`, `partial` y
`failed` cuyo `finished_at` tiene al menos ese número de días de 86400 segundos;
los trabajos en cola o en proceso nunca se borran por retención.

Primero se marca `expired` de forma durable, con `expired_at`, y se retira la ruta
de descarga. Luego se borran original, intentos, publicación y publicación temporal;
`purged_at` se registra solo al completar la limpieza. Si falta un archivo, se
considera ya eliminado; ante un fallo de borrado se conserva `expired` y se reintenta
al arrancar o en la siguiente pasada. La recuperación nunca reencola un expirado.
Desactivar la variable detiene las siguientes pasadas de retención.

`GET /jobs/{id}` conserva el registro y devuelve `expired`; la descarga responde
`410 Gone`, también si una limpieza concurrente elimina el archivo durante la
petición. Se conservan los metadatos del trabajo, su diagnóstico y versiones, y los
acumulados de métricas. `created_at` no determina la expiración. Para registros
históricos sin fecha terminal, la migración fija `finished_at` al instante de la
migración, dando el plazo completo antes de poder expirar.
