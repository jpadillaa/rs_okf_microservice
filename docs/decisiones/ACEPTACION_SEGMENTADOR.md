# Aceptación del segmentador

Registro de la aceptación del MVP del segmentador para RAG ([plan 5](../planes/PLAN_5_MVP_SEGMENTACION_PARA_RAG.md), SEG7): la imagen, la integración completa por HTTP con el corpus público, la identidad de las entregas y la medición de capacidad de una réplica. [Especificación](../especificacion/SEGMENTACION_PARA_RAG.md) · [Arquitectura técnica](../arquitectura/ARQUITECTURA_TECNICA_SEGMENTACION_PARA_RAG.md)

## 1. Imagen

`docker build --target segmenter -t okf-segmenter:smoke .` construye la imagen del segmentador desde el mismo `Dockerfile` que la del conversor y con la misma base de compilación, fijada por digest. Comparte con ella la etapa de dependencias de cargo-chef. La imagen del conversor sigue siendo la etapa final, la que se construye sin `--target`.

| Aspecto | Valor |
| --- | --- |
| Base | `scratch`, con el ejecutable y las bibliotecas que enlaza (`ldd`), como el conversor |
| Contenido | `okf-segmenter`, con el esquema del perfil 1.28.0 y el vocabulario `cl100k_base` incluidos en el ejecutable |
| Tamaño | 19,4 MB (19 360 695 bytes; `linux/arm64`) |
| Cuenta | UID 10001, sin shell |
| Área temporal | `/work` (`OKF_SEG_WORK_DIR`), propiedad del UID 10001 y modo 0700 |
| Puerto | 8090 (`OKF_SEG_ADDR`) |
| Orden por defecto | `okf-segmenter serve` |

Sin red de salida, base de datos ni modelos. Al arrancar, el registro indica si Landlock está disponible para el hijo; en Docker Desktop lo está (ABI 8).

## 2. Integración por HTTP

`tools/seg_smoke.sh IMAGEN [CORPUS]` arranca la imagen con dos cupos y ejecuta `uv run tools/seg_acceptance.py`. El script envía cada ZIP del corpus a `POST /v1/segmentations`, primero de uno en uno y después con cuatro clientes, y verifica cada entrega contra su bundle de entrada:

- las cuatro entradas del ZIP en su orden y la copia exacta de `conversion-report.md`;
- `bundle_sha256` frente a la huella del ZIP enviado y `source_file.sha256` frente al original incluido;
- los recuentos del manifiesto, la suma por unidad y el número de líneas;
- que cada hijo tenga un padre de su unidad y esté dentro de su texto;
- el 100 % de las citas de padres e hijos: intervalo dentro del texto y en límites de carácter UTF-8, localizador idéntico al del concepto en el bundle (frontmatter o archivo `block_spans`) y, con precisión `cell`, `cell_range` dentro del rango de la región;
- los pasajes conocidos de SEG3 a SEG5: `u-2` con sus cajas en `informe_tecnico`; `F_1=(2PR)/(P+R)` en `b-7` en `guia_tecnica`; la ecuación de la forma 4 en `rich`; y, en `ventas_trimestrales`, los bytes `[140, 146)` de la fila 250, que son `777.75`, citados en `F250` con la fórmula `=D250*E250`.

Ante un `503`, el cliente reintenta el mismo ZIP y cuenta el reintento. Sin cupo libre, el servicio responde y cierra antes de leer el cuerpo, así que un cliente que aún envía puede ver la conexión rota en lugar del `503`; el script la trata igual. La CI ejecuta la misma aceptación en cada pull request: genera el corpus con la imagen del conversor recién construida (`tools/seg_corpus.sh`) y lo envía a la imagen del segmentador.

## 3. Identidad de las entregas

`crates/okf-segmenter/tests/identity.rs` comprueba los dos criterios de identidad:

- **El mismo contenido con otros bytes de ZIP.** Se reempaqueta `guia_tecnica` con otro orden y sin compresión. Cambian `bundle_sha256` y `result_id`, y cada fragmento con la misma unidad, ordinal y texto conserva su `chunk_id`.
- **Dos bundles no reproducibles con el mismo `conversion_id`.** Ambos llevan `reproducible: false` y difieren en el texto de un concepto, como dos ejecuciones con OCR. Se distinguen por `result_id`.

## 4. Resultados del 13 de diciembre de 2026

**Revisiones.**

- Segmentador: rama `claude/seg7-acceptance`, sobre `43a9d85` (SEG6).
- Productor: imagen del conversor `sha256:3c9902d892de…`, commit `a0fc205`, perfil 1.28.0.
- Configuración de conversión: la del servicio por defecto, con OCR activo en PDF.

**Corpus.** 32 ZIP publicados por `GET /jobs/{id}/bundle`: 13 PDF, 9 DOCX, 7 PPTX y 3 XLSX.

**Entorno.** Docker Desktop 29.10.1 en macOS, máquina virtual `linux/aarch64` con kernel 7.0.14, 8 CPU y 7,7 GiB.

**Configuración del segmentador.** Los valores por defecto, salvo `OKF_SEG_SLOTS=2`.

Los 32 ZIP terminaron con `200`, y las 32 entregas superaron todas las comprobaciones, con 8033 citas resueltas. Con cuatro clientes y dos cupos, once peticiones recibieron `503 temporarily_unavailable` y su reintento terminó.

**De una en una** (32 ZIP en 2,4 s):

| Formato | ZIP | Citas | Cliente ms (mediana / máx.) | Hijo ms máx. | Entrada KiB máx. | Salida KiB máx. | Memoria del hijo MiB máx. | Disco KiB máx. |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| PDF | 13 | 1126 | 51 / 121 | 87 | 2407 | 43 | 33 | 2415 |
| DOCX | 9 | 563 | 53 / 92 | 68 | 59 | 30 | 33 | 89 |
| PPTX | 7 | 1876 | 47 / 146 | 114 | 3730 | 96 | 35 | 3826 |
| XLSX | 3 | 4468 | 56 / 109 | 105 | 49 | 121 | 45 | 169 |

**Cuatro clientes sobre dos cupos** (32 ZIP en 1,3 s):

| Formato | Cliente ms (mediana / máx.) | Hijo ms máx. | Memoria del hijo MiB máx. | Reintentos tras `503` |
| --- | --- | --- | --- | --- |
| PDF | 53 / 97 | 82 | 33 | 0 |
| DOCX | 57 / 80 | 60 | 33 | 9 |
| PPTX | 49 / 149 | 114 | 35 | 2 |
| XLSX | 49 / 118 | 111 | 45 | 0 |

Las columnas son:

- **Cliente ms:** la petición completa vista por el cliente.
- **Hijo ms:** el proceso hijo, es decir, la admisión, la segmentación, la escritura y la verificación.
- **Memoria del hijo:** su `ru_maxrss`.
- **Disco:** la entrada más la salida en el directorio de la petición.

La memoria del supervisor en reposo fue de 4,7 MiB. El tiempo lo dominan la admisión y la verificación, no el cálculo de fragmentos: el ZIP de mayor tamaño (PPTX `s1`, 3,7 MiB) se resolvió en 114 ms de hijo.

## 5. Límites de despliegue

Se mantienen los valores por defecto. Con el corpus, el mayor consumo queda dos órdenes de magnitud por debajo de cada límite.

| Variable | Valor | Uso máximo observado | Comportamiento al alcanzarlo |
| --- | --- | --- | --- |
| `OKF_SEG_SLOTS` | 1 (2 en la medición) | 2 ocupados | Una petición adicional recibe `503 temporarily_unavailable`; el reintento termina (sección 4). |
| `OKF_SEG_MAX_UPLOAD_MB` | 512 | 3,7 MiB | Con 1 MiB, el ZIP de 3,7 MiB recibe `413 limit_exceeded`. |
| `OKF_SEG_MAX_ZIP_ENTRIES` | 20000 | menos de 200 | Con 10 entradas, `413 limit_exceeded` en la admisión. |
| `OKF_SEG_MAX_MEMORY_MB` | 2048 | 45 MiB | Con 64 MiB (el mínimo admitido), el mayor ZIP termina con `200`. Una asignación rechazada responde `413`, como comprueba la sonda de aislamiento en Linux. |
| `OKF_SEG_MAX_OUTPUT_MB` | 1024 | 121 KiB | El mínimo admitido, 1 MiB, no se alcanza con el corpus; un valor 0 impide arrancar. La sonda de Linux comprueba el `413` por `SIGXFSZ`. |
| `OKF_SEG_TIMEOUT_S`, `OKF_SEG_MAX_CPU_S` | 300 | 0,12 s | Al vencer el plazo, `503`, y se descartan el hijo, el directorio y el cupo (`tests/lifecycle.rs`). |

La medición fija el punto de partida de un despliegue con un cupo por réplica. Un corpus real con documentos más grandes debe repetir la medición antes de subir los cupos o bajar los límites.

## 6. Reproducir

Corpus del segmentador, generado con la imagen del conversor (OCR activo por defecto):

```bash
tools/seg_corpus.sh okf-microservice:smoke
```

Imagen del segmentador:

```bash
docker build --target segmenter --build-arg OKF_BUILD_COMMIT="$(git rev-parse HEAD)" -t okf-segmenter:smoke .
```

Aceptación por HTTP, de una en una y con cuatro clientes:

```bash
tools/seg_smoke.sh okf-segmenter:smoke
```

Para una sola pasada con otra concurrencia o con el resultado en JSON, se ejecuta directamente `uv run tools/seg_acceptance.py URL CORPUS --concurrency N --container NOMBRE --json SALIDA` contra un contenedor en marcha.
