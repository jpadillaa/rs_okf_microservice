# Microservicio de segmentación de bundles OKF para RAG

Propuesta de diseño del 19 de noviembre de 2026. La versión `1.0` del contrato del segmentador consume los perfiles documentales OKF `1.24.0`, `1.25.0`, `1.26.0`, `1.27.0` y `1.28.0` (ampliado el 27 de noviembre y el 2 de diciembre de 2026). El 11 de diciembre de 2026, antes de implementarse, la estrategia plana `estructura-1` se sustituyó por `estructura-2`, de padres e hijos, con los dos topes configurables (sección 4). El 12 de diciembre se añadió a cada hijo `embed_text`, el texto que se convierte en embedding con su contexto delante, y se precisó que las partes de una tabla dividida llevan sus encabezados en `columns`. El 13 de diciembre, con el primer recorrido HTTP (plan 5, SEG3), los identificadores del ejemplo de la sección 2 se actualizaron al bundle del perfil `1.28.0`: los anteriores procedían de un perfil previo.

El servicio recibe un bundle OKF y produce fragmentos de texto que un índice de búsqueda puede incorporar. Cada fragmento conserva una ruta de regreso al archivo original, con la precisión que permite la fuente. Por ejemplo, al recuperar el importe de una venta, el consumidor podrá mostrar el valor junto con su hoja y celda. El mismo contrato permite señalar un párrafo en un PDF o una forma en una diapositiva.

Los fragmentos son de dos tamaños. Los **hijos**, pequeños, se indexan y se comparan con la consulta. Cada hijo pertenece a un **padre**, mayor, que es lo que se entrega al modelo que responde. Así la búsqueda compara textos enfocados y la respuesta recibe la sección, la diapositiva o el tramo completo al que pertenecen.

El conversor extrae y valida el documento. El segmentador decide qué texto agrupar y cómo citarlo. El indexador posterior calcula embeddings y gestiona qué versión del documento está vigente. El sistema de recuperación aplica los permisos al servir resultados. [Perfil OKF documental](ESPECIFICACION_OKF.md) · [Alcance del contrato del productor](../planes/PLAN_3_CONTRATO_DE_SALIDA_PARA_RAG.md)

## 1. Contrato de entrada

**`POST /v1/segmentations`** recibe `Content-Type: application/zip`. El cuerpo es el ZIP completo que publica `GET /jobs/{id}/bundle` en el conversor. La operación del MVP es síncrona. Quien invoca el servicio conserva el bundle y su asociación con el sistema de origen mientras necesite resolver citas. El segmentador puede trabajar con ambos servicios desplegados por separado.

| Dato | Fuente y regla de admisión |
| --- | --- |
| Formato y versión | `index.md` declara OKF `0.2`. Se admiten los perfiles `1.24.0`, `1.25.0`, `1.26.0`, `1.27.0` y `1.28.0` y los formatos `pdf`, `docx`, `pptx` y `xlsx`. Los cinco perfiles tienen los mismos campos, localizadores y archivos; el `1.25.0`, el `1.27.0` y el `1.28.0` solo cambian cómo el adaptador PDF infiere encabezados y lee el texto, y el `1.26.0` acota las celdas combinadas XLSX al rango con contenido, de modo que el segmentador los trata igual. Un perfil anterior o posterior recibe el diagnóstico `unsupported_profile` para que el cliente distinga incompatibilidad de corrupción. |
| Identidad | `documento.md` y `conversion-report.md` deben concordar en perfil, conversor, configuración, `conversion_id` y, cuando existan, `document_key`, `access` y `reproducible`. Se comprueban la huella del original incluido, la derivación de `conversion_id` y el `unit_id` de cada concepto según el perfil. |
| Estado de origen | Se aceptan `complete` y `partial` del frontmatter del informe. Un bundle parcial válido aporta evidencia utilizable. Su estado y su informe acompañan el resultado. Un trabajo fallido del conversor carece de bundle publicable. |
| Integridad | Se exige la conformidad del bundle con el perfil, incluido su esquema, relaciones, marcadores, localizadores y recursos referenciados. Las rutas de las entradas ZIP deben ser internas y únicas. Un enlace del perfil como `/contenido/texto.spans.json` se resuelve desde la raíz **del bundle**. Los enlaces externos se tratan como datos. Cada bundle se valida con el esquema de su versión: los del `1.24.0` al `1.27.0` coinciden con el del `1.28.0` salvo la constante de `profile_version`, y se conservan en el historial de Git. [Esquema admitido](perfil-1.28.0.schema.json) |

### Respuestas HTTP

| HTTP | Resultado |
| --- | --- |
| `200 application/zip` | Resultado completo de la operación descrito en la sección 2, incluso si el origen es parcial o hay cero fragmentos. Se termina de validar la salida antes de comenzar la respuesta. |
| `400` / `415` | `invalid_archive` para un cuerpo vacío o ZIP ilegible, o `unsupported_media_type` si el tipo de contenido es incorrecto. |
| `413` | `limit_exceeded` si la entrada supera los límites documentados del despliegue en bytes comprimidos, bytes expandidos o número de entradas, o si su procesamiento supera los límites de memoria, CPU o tamaño de salida de la réplica. |
| `422` | `unsupported_profile`, `unsupported_format` o `invalid_bundle`. Este último incluye una huella discordante, una ruta insegura, un marcador roto o la ausencia de un recurso obligatorio. |
| `500` | `internal_error` si la entrega no supera la verificación previa a la descarga. La salida no se publica. |
| `503` | `temporarily_unavailable` si el servicio no puede terminar por capacidad o por un fallo transitorio. Es seguro reenviar el mismo ZIP. |

Los errores se devuelven como `application/json` con `code` y `message` de tipo cadena, por ejemplo `{"code":"invalid_bundle","message":"El archivo de localizadores declarado por el concepto está ausente."}`. El mensaje puede identificar la ruta interna afectada. El contenido del original y el valor de `access` se mantienen fuera de los diagnósticos.

## 2. Contrato de salida

El ZIP contiene cuatro archivos en su raíz. Los JSON usan UTF-8. `parents.jsonl` y `chunks.jsonl` tienen un objeto JSON por línea, en orden documental. El manifiesto, los padres y los hijos forman una entrega indivisible.

| Archivo | Qué recibe el consumidor |
| --- | --- |
| `manifest.json` | Identidad de la entrada y de la estrategia con sus topes, estado de origen y de segmentación, inventario de unidades y recuentos de padres e hijos. |
| `parents.jsonl` | Padres: texto completo que se entrega al modelo que responde, con su contexto y sus citas. El indexador los guarda en un almacén de documentos, no en el índice vectorial. Un archivo de cero bytes representa cero padres. |
| `chunks.jsonl` | Hijos: texto citable, texto para el embedding con su contexto delante, citas resolubles y el padre al que pertenecen. Un archivo de cero bytes representa cero hijos. |
| `conversion-report.md` | Copia exacta del informe de origen, con sus incidencias y observaciones. Se conserva para consulta bajo los mismos permisos del documento. |

### Manifiesto

| Campo | Tipo y significado |
| --- | --- |
| `contract_version`, `strategy` | Cadenas. En el MVP valen `1.0` y `estructura-2`. |
| `strategy_params`, `strategy_sha256` | Objeto `{parent_max_tokens, child_max_tokens}` con los enteros de la configuración que produjo la entrega (sección 4) y huella de la estrategia con esos valores según la sección 3. |
| `bundle_sha256`, `result_id` | Cadenas hexadecimales. Identifican el ZIP de entrada exacto y el resultado según la sección 3. |
| `format`, `profile_version`, `converter_version`, `converter_commit`, `conversion_id`, `settings_sha256` | Cadenas tomadas del bundle validado. |
| `source_file`, `document_title` | Objeto `{path, sha256}` y título de `documento.md`. La ruta resuelve dentro del ZIP identificado por `bundle_sha256`. |
| `document_key`, `access` | Cadenas opcionales, presentes exactamente cuando las aporta el bundle. `access` conserva, una vez decodificada la cadena JSON, los mismos bytes UTF-8 del valor de origen, incluidos sus espacios. |
| `source_status`, `reproducible` | `complete` o `partial` del informe y booleano que vale `false` si el productor lo declara. En el perfil admitido, la ausencia de esa marca se representa como `true`. |
| `segmentation_status`, `parent_count`, `chunk_count` | `complete` si se representó todo el texto elegible según la sección 4. `partial` si hubo texto elegible que no pudo citarse. Los enteros son el número exacto de líneas de `parents.jsonl` y de `chunks.jsonl`. |
| `units` | Lista de todos los conceptos de `contenido/`, incluidos los que produzcan cero fragmentos. Cada entrada contiene `unit_id`, `title`, `parent`, `parent_count`, `chunk_count` y `notices`. Aquí `parent` es la ruta del concepto padre en el bundle, no un padre de segmentación. Se copian las rutas `parent`, `previous` y `next` del frontmatter cuando correspondan. |

Cada elemento de `notices` tiene `code` y `detail` de tipo cadena, y `span_id` cuando existe. `excluded_by_policy` identifica contenido fuera de la selección editorial del MVP, `no_text` indica ausencia de texto elegible, `coarse_citation` señala una cita a nivel de concepto y `uncitable_text` registra una omisión de texto elegible sin localizador aplicable. Solo el último determina `segmentation_status: partial`. Un concepto de imagen sin texto puede tener cero fragmentos y una segmentación completa. Un marcador presente que apunta a un identificador inexistente invalida la entrada.

### Hijo, padre y cita

Cada línea de `chunks.jsonl` es un hijo:

| Campo | Tipo y regla |
| --- | --- |
| `chunk_id`, `unit_id`, `ordinal` | Identificador del hijo, identificador OKF del concepto y entero desde 1, consecutivo dentro de ese concepto. |
| `parent_id` | Identificador del padre que contiene el hijo. Resuelve exactamente una línea de `parents.jsonl` del mismo `unit_id`. |
| `text` | Cadena no vacía. Es el texto que se cuenta en tokens, se cita y se muestra. |
| `embed_text` | Cadena no vacía: `text` con el título del documento, la ruta de títulos y, si existen, las columnas delante (paso 8 de la sección 4). Es lo que el indexador convierte en embedding y en términos de búsqueda léxica. El contexto antepuesto no es evidencia: ninguna cita apunta a él y no se muestra como texto del original. |
| `channel`, `headings` | Canal `main`, `footnote` o `speaker_notes` y lista de títulos de la unidad y subsecciones, de mayor a menor nivel. Los títulos facilitan la búsqueda contextual. La evidencia citable se identifica en `citations`. |
| `columns` | Lista opcional de encabezados de columna, en orden, cuando se divide una fila o tabla y su cabecera queda fuera de `text`. |
| `flags` | Lista, posiblemente vacía. Admite `draft`, `title_inferred`, `ocr`, `visual_only` y `view_hides_text` cuando los declara el bundle para el contenido o su unidad. Una señal de OCR a nivel de unidad se conserva con ese alcance. |
| `document_key`, `access`, `source_status` | Misma presencia y valores que en el manifiesto. Esto permite cargar fragmentos por separado y aplicar la política de acceso del origen. |
| `citations` | Lista no vacía, en orden de aparición en `text`. Cada dato o pasaje sustantivo debe tener al menos una cita. Un fragmento puede contener varios pasajes del mismo concepto. |

Cada línea de `parents.jsonl` es un padre, con los mismos campos que un hijo salvo `chunk_id`, `parent_id` y `embed_text`, porque los padres no se indexan:

| Campo | Tipo y regla |
| --- | --- |
| `parent_id`, `unit_id`, `ordinal` | Identificador del padre, identificador OKF del concepto y entero desde 1, consecutivo dentro de ese concepto. |
| `text` | Cadena no vacía con el texto elegible de los bloques del padre, en orden, incluidos los títulos de los subapartados que contiene, como líneas propias. Es lo que recibe el modelo que responde. |
| `channel`, `headings`, `columns`, `flags`, `document_key`, `access`, `source_status`, `citations` | Mismas reglas que en el hijo, aplicadas al texto del padre. `headings` lleva los títulos que encierran el padre; los de dentro están en `text`. |

Los hijos de un padre, en orden, cubren todo su texto citable sin solaparse. Cada cita de un hijo aparece también entre las del padre, con los intervalos medidos sobre el texto de cada uno. El recuperador que encuentre varios hijos del mismo padre entrega ese padre una sola vez.

Una cita contiene `start_byte` y `end_byte`, intervalo UTF-8 de `text` con inicio incluido y fin excluido, y `span`, copia del localizador OKF con `id`, `source_id`, `kind` y sus campos por formato. Debe cumplirse `0 ≤ start_byte < end_byte ≤ longitud UTF-8 de text` y ambos extremos deben caer en límites de caracteres. La clave `(unit_id, span.id)` resuelve el pasaje y `span.source_id` resuelve el recurso original. Los separadores de presentación pueden quedar fuera de los intervalos.

`precision` vale `span` para un bloque, una forma o una región identificada, `unit` cuando la evidencia solo ubica el concepto completo, y `cell` para una celda o subrango de Excel demostrado. Con `cell` se exige `cell_range` en notación A1 dentro de `span.range`. En una cita a una celda se añade `cell_record` si el recurso JSONL contiene su registro.

**Ejemplo de una línea de `chunks.jsonl`**, expandida para lectura, con los topes por defecto. El texto y la caja corresponden a la primera sección de la muestra pública del informe técnico, convertida con el perfil `1.28.0` y la configuración de su referencia (OCR desactivado); `conversion_id` depende del perfil y de la configuración, y con él cambian `unit_id`, `parent_id` y `chunk_id`. Esa sección solo tiene el bloque `u-2`, de unos 45 tokens. En `embed_text`, el título del documento aparece una vez porque coincide con el único título de `headings`. Por eso forma un único padre, con `parent_id` `2225cdf771bad47428f318b58397fddc3cc1ed4e746a0d24a3be5927cae72a81`, el mismo texto y la misma cita, y un único hijo, aunque quede por debajo del mínimo: un hijo nunca cruza su padre. [Concepto](../../examples/pdf/esperado/muestras/informe_tecnico/contenido/seccion-001.md) · [Localizadores](../../examples/pdf/esperado/muestras/informe_tecnico/contenido/seccion-001.spans.json)

```json
{
  "chunk_id": "e5d5cc4d0cba367eb2dc143be30515a07828b0454d180c8ee4b3aef85bed7ccb",
  "parent_id": "2225cdf771bad47428f318b58397fddc3cc1ed4e746a0d24a3be5927cae72a81",
  "unit_id": "90391b29e50ccedf705564393c6798c9a8a70c5834e015614f527553fea4ffb7/contenido/seccion-001.md",
  "ordinal": 1,
  "text": "Este informe describe la migración ficticia de un sistema de inventario a una nueva plataforma. Todos los nombres, cifras y fechas son artificiales y solo sirven para probar la conversión de documentos.",
  "embed_text": "Informe técnico de migración\n\nEste informe describe la migración ficticia de un sistema de inventario a una nueva plataforma. Todos los nombres, cifras y fechas son artificiales y solo sirven para probar la conversión de documentos.",
  "channel": "main",
  "headings": ["Informe técnico de migración"],
  "flags": [],
  "source_status": "complete",
  "citations": [{
    "start_byte": 0, "end_byte": 204, "precision": "span",
    "span": {
      "id": "u-2", "source_id": "original", "kind": "pdf_pages", "from": 1, "to": 1,
      "boxes": [{"page": 1, "x0": 72.00, "top": 104.53, "x1": 512.54, "bottom": 142.03}]
    }
  }]
}
```

## 3. Identidad, permisos y versiones

Sea `H` el SHA-256 de los bytes, en hexadecimal minúsculo. En las fórmulas siguientes se codifica el texto en UTF-8, `LF` es un byte `0x0a`, `||` concatena y `decimal` escribe un entero sin ceros iniciales.

```text
bundle_sha256   = H(bytes del ZIP recibido)
strategy_sha256 = H("okf-strategy-v1" || LF || strategy || LF || "parent_max_tokens=" || decimal(parent_max_tokens) || LF || "child_max_tokens=" || decimal(child_max_tokens))
result_id       = H("okf-segmentation-v1" || LF || strategy_sha256 || LF || bundle_sha256)
parent_id       = H("okf-parent-v1" || LF || strategy_sha256 || LF || unit_id || LF || decimal(ordinal del padre))
chunk_id        = H("okf-chunk-v1" || LF || strategy_sha256 || LF || unit_id || LF || decimal(ordinal) || LF || text)
```

Con los topes por defecto, `strategy_sha256` vale `33dc077e05dd6c36ed9a20b757903e9ae57326e035ea0bc54849eca16e881cbd`.

Reintentos y peticiones simultáneas con el mismo ZIP, estrategia y topes producen el mismo manifiesto lógico, los mismos padres e hijos y el mismo orden. Reempaquetar el ZIP puede cambiar `result_id` y conservar los `parent_id` y `chunk_id`. Cambiar un tope cambia `strategy_sha256` y, con él, todos los identificadores: el consumidor reconoce así que la entrega pide reindexar. Cuando el OCR declara `reproducible: false`, dos conversiones pueden compartir `conversion_id` y diferir en contenido. La huella del ZIP distingue los artefactos concretos. Todo cambio en las reglas que pueda alterar texto, límites, citas u orden exige una nueva `strategy`.

El consumidor incorpora cada hijo bajo la clave `(ámbito de origen, result_id, chunk_id)` y cada padre bajo `(ámbito de origen, result_id, parent_id)`. El ámbito lo aporta el sistema que invoca el servicio, por ejemplo una colección de un cliente. `chunk_id` puede repetirse en documentos con claves o permisos diferentes. `access` ausente representa una política desconocida que debe resolver el sistema de origen antes de publicar. El indexador activa una versión según la política de vigencia del origen. Una revocación de acceso se aplica desde su entrada en vigor, incluso durante una reindexación. Si falta `document_key`, el segmentador carece de evidencia para relacionar dos versiones.

## 4. Estrategia de segmentación `estructura-2`

La estrategia forma primero los padres y después, dentro de cada uno, los hijos. Sus dos topes se fijan en la configuración del despliegue:

| Variable | Por defecto | Admitido | Qué limita |
| --- | --- | --- | --- |
| `OKF_SEG_PARENT_MAX_TOKENS` | `2000` | De 4 × `OKF_SEG_CHILD_MAX_TOKENS` a 8000 | Tokens de `text` de un padre: el contexto que recibe el modelo por cada padre recuperado. |
| `OKF_SEG_CHILD_MAX_TOKENS` | `256` | De 64 a 512 | Tokens de `text` de un hijo: lo que se convierte en embedding. |

Las variables se leen del entorno o de un archivo de variables (`.env`, o el que indique `--env-file`), con prioridad para el entorno, como en el conversor. Un valor ausente toma el defecto. Un valor no entero o fuera de rango impide arrancar el servicio, para que una errata no produzca entregas con otros topes. Los objetivos y el mínimo se derivan de los topes, sin variables propias: el objetivo del padre es `⌊3 × parent_max_tokens / 4⌋`, el del hijo `⌊4 × child_max_tokens / 5⌋` y el mínimo del hijo `⌊child_max_tokens / 4⌋`. Con los valores por defecto: padres de hasta 2000 tokens con objetivo de 1500, e hijos de 64 a 256 con objetivo de 204.

Los valores por defecto salen de medir 261 conceptos y unos 12 600 bloques de los ejemplos públicos y de los originales privados. Con 2000 tokens, cada concepto PPTX y DOCX es un único padre, y el 94 % del texto del PDF privado de 346 páginas cabe en padres de un subapartado. La mediana de un bloque es de unos 13 tokens y el 75 % no llega a 32, así que un bloque solo no sirve de hijo. Con cinco padres recuperados, el contexto queda en unos 10 000 tokens. Un tope de hijo de 256 deja margen para el contexto de `embed_text`, de hasta 128 tokens, sin superar los 512 tokens de los modelos de embeddings más limitados. La calidad de recuperación con otros valores se medirá cuando exista un índice.

Los topes forman parte de la identidad de la entrega (sección 3) y se declaran en `strategy_params`. Dos despliegues con distintos topes producen entregas distinguibles con la misma `strategy`. Un cambio de regla, en cambio, exige una `strategy` nueva.

1. **Recorrer el contenido en orden.** Seguir el índice de `contenido/` y las relaciones entre unidades. Procesar cada unidad una vez. Leer `documento.md`, los índices y el informe para obtener metadatos. La política inicial limita el texto buscable a los conceptos de `contenido/`. El material exclusivo de `documento.md`, como los encabezados y pies repetidos, queda disponible en el bundle.
2. **Resolver las marcas antes de limpiar Markdown.** `okf-source-span` y `okf-generated` se aplican únicamente al siguiente bloque según el perfil. Dentro de código literal son texto. Se descarta el bloque editorial marcado, se conservan los pasajes originales que lo rodean y se separa `description` del texto buscable. Las imágenes de vista previa, los rótulos de navegación y las descripciones automáticas quedan como metadatos. Un texto alternativo sustantivo y un pie de figura sí pueden producir evidencia.
3. **Preparar los bloques.** Los títulos abren contexto en `headings`. En prosa se retiran los delimitadores de énfasis y se conserva el texto visible de los enlaces. En código se retiran las cercas y se conservan caracteres, sangría y líneas vacías. Cada elemento de una lista ocupa una línea con su viñeta (`- `) o su número (`1. `), sangrada dos espacios por nivel; cada fila de una tabla ocupa una línea con sus celdas separadas por ` | `, la de encabezado primero y sin la fila de guiones; una cita en bloque se escribe sin `>`, un bloque por línea. Las vistas de página y de diapositiva que adjunta el conversor (`Vista de la página N`, `Vista de la diapositiva N`) no aportan texto. Los saltos de línea de `text` se representan con LF. Las filas XLSX siguen la regla específica de la sección 5. Un bloque sin marcador propio solo puede usar un localizador superior que efectivamente lo contenga. Si se usa, registrar `coarse_citation`. Si falta, registrar `uncitable_text`.
4. **Contar tokens.** Los topes, objetivos y mínimos se miden sobre `text` con `cl100k_base` de `tiktoken 0.9.0` y codificación ordinaria, incluso para cadenas que coincidan con tokens especiales. Los campos de contexto viajan aparte y el contexto de `embed_text` tiene su propio límite (paso 8). Quien elija `OKF_SEG_CHILD_MAX_TOKENS` debe dejar sitio para ese contexto dentro de la ventana de su modelo de embeddings. [Definición del tokenizador](https://github.com/openai/tiktoken/blob/0.9.0/tiktoken_ext/openai_public.py)
5. **Formar los padres.** Dentro de cada unidad y canal, sin solapamiento. Cada bloque elegible pertenece a un solo padre:
   - si el texto elegible cabe en `parent_max_tokens`, forma un único padre: la sección, la diapositiva o la región;
   - si no cabe, se divide por subapartados (encabezados de nivel 2 a 6 dentro del concepto) y se juntan subapartados consecutivos mientras no superen el objetivo del padre; un encabezado de nivel superior al de los subapartados reunidos cierra el padre;
   - un subapartado que sigue sin caber en el tope se divide en tramos de bloques consecutivos de hasta el objetivo. En PDF, el corte se adelanta al último cambio de página dentro del tramo si deja al menos la mitad del objetivo;
   - un bloque que solo excede el tope se parte según el paso 7.
6. **Formar los hijos dentro de cada padre.** Se juntan bloques consecutivos del mismo subapartado, separados por dos saltos LF, hasta el objetivo del hijo. Párrafos y listas pueden compartir hijo, de modo que una frase que introduce una lista queda con ella. Tablas y bloques de código forman hijos propios. Un resto por debajo del mínimo se une al hijo anterior del mismo subapartado si juntos no superan `child_max_tokens`; si no, queda como hijo pequeño, porque un hijo nunca cruza su padre ni su subapartado. Los hijos no se solapan. Las filas XLSX siguen la regla de la sección 5.
7. **Partir un bloque sobredimensionado**, frente al tope del padre o del hijo según el paso. Conservar el prefijo más largo que quepa, primero por filas en tablas, elementos en listas o líneas en código. En prosa, o si una unidad de esas sigue excediendo el máximo, cortar en el último espacio que quepa y, en su ausencia, entre caracteres Unicode. Continuar desde el corte. Conservar la cita del bloque al que pertenece cada parte. Las filas tabulares conservan sus encabezados como contexto, aun si una celda obliga a dividir la fila. Cuando una tabla se reparte entre varios hijos o padres, la primera parte conserva la fila de encabezado en `text` y cada parte siguiente lleva esos encabezados, en orden, en `columns`; no se repiten en `text`, para que los hijos sigan sin solaparse y cada cita apunte a una sola posición. Una caja de bloque sigue teniendo precisión de bloque después del corte.
8. **Componer `embed_text` de cada hijo.** El contexto son estas líneas, en orden y separadas por LF: `document_title` del manifiesto; los títulos de `headings` unidos por ` > `, tras omitir los que coinciden exactamente con la línea anterior del contexto; y, si el hijo tiene `columns`, `Columnas: ` seguido de los encabezados unidos por ` | `. Una línea que queda vacía se omite. `embed_text` es el contexto, dos LF y `text`; sin contexto, es igual a `text`. El contexto, contado con sus dos LF finales, no supera `⌊child_max_tokens / 2⌋` tokens (128 con el valor por defecto). Si lo supera, se retiran primero los títulos de mayor nivel, conservando los más cercanos al hijo, y después el título del documento. Si las columnas siguen sin caber, se conservan las primeras columnas completas que quepan y, si no cabe ni una, se corta el texto de la primera según el paso 7. Así `embed_text` no supera `child_max_tokens + ⌊child_max_tokens / 2⌋` tokens: 384 con los valores por defecto. La receta forma parte de la estrategia: cambiarla exige una `strategy` nueva.

## 5. Cómo se cita cada formato

| Formato | Formación del fragmento | Cita y casos especiales |
| --- | --- | --- |
| **PDF** | Seguir el orden editorial de la sección. Un párrafo que el productor unió a través de dos páginas se procesa como un bloque. Conservar la transcripción OCR identificada y su señal de incertidumbre. Una página exclusivamente visual se registra con `no_text` cuando carece de texto elegible. | Resolver el marcador en `source_spans` y en el archivo señalado por `block_spans`. Copiar `pdf_pages` con el intervalo de páginas físicas y **todas** sus cajas, en puntos y sin aplicar `/Rotate`. La etiqueta impresa opcional se puede consultar en `documento.md.page_labels`. |
| **DOCX** | Seguir la vista final del cuerpo. Separar párrafos, listas y tablas bajo sus encabezados. Emitir notas al pie y finales en `footnote`. Excluir los comentarios de revisión, el historial de cambios y el texto oculto de las secciones auxiliares del conversor. | Copiar `docx_blocks.from/to`, numerados desde 1. Una lista con un solo marcador conserva el intervalo completo. Una nota sin marcador puede citar el bloque que contiene su llamada si el número y el tipo de nota resuelven inequívocamente. En caso contrario se aplican las reglas de cita superior. |
| **PPTX** | Mantener los límites de la diapositiva. Agrupar contenido presentado en `main` y emitir las notas del presentador en `speaker_notes`. Los comentarios de revisión y las diapositivas que el productor señala como ocultas quedan registrados con `excluded_by_policy`. Una diapositiva con solo un título explícito citable puede producir un fragmento con ese título. | Citar `pptx_shape` en los bloques con marcador de forma, copiando `shape_id` y la geometría en EMU cuando exista. Para un título, una nota o un bloque sin forma identificada, usar `pptx_slide` con su `slide_index` y `slide_id` cuando exista. La forma del bloque anterior no se hereda. |
| **XLSX** | Procesar regiones de hojas visibles. En las pequeñas, leer la tabla o la lista con su marcador. En `Sheet Region`, leer el CSV completo y enriquecer por dirección con el JSONL de celdas cuando exista. Visitar el concepto hijo una sola vez. La muestra Markdown y el enlace de la hoja padre solo sirven para navegar. | Conservar el `xlsx_range` de la región. Derivar la dirección desde la esquina superior izquierda y la posición del registro CSV, respetando filas vacías y campos entrecomillados con saltos de línea. En una tabla Markdown se usa el número real de `Fila` y en una lista, la dirección explícita. Emitir `cell_range` solo con una correspondencia demostrable. |

**Secciones auxiliares de DOCX y PPTX.** El conversor escribe sus secciones auxiliares con un encabezado de nivel 2 sin marcador; los encabezados del original siempre llevan el suyo. En DOCX, «Notas al pie» y «Notas finales» producen un bloque por nota en el canal `footnote`, sin la etiqueta `[nota N]`, que cita el bloque del cuerpo que contiene su llamada si es el único que la contiene, y si no, el concepto; «Comentarios de revisión», «Revisiones pendientes» y «Texto oculto» se registran con `excluded_by_policy` y no aportan texto. En PPTX, «Contenido» es el canal `main` y «Notas del presentador», `speaker_notes`; ninguno de los dos títulos entra en `text` ni en `headings`. «Vista visual» es metadato y «Comentarios de revisión» queda excluido. La nota generada «Diapositiva oculta en la presentación original.» excluye la diapositiva entera, y el texto alternativo automático «Imagen K de la diapositiva N» no aporta texto. Los fragmentos de `footnote` y `speaker_notes` llevan en `headings` solo el título del concepto.

**Filas de Excel.** El hijo es una fila de datos de una región, aunque quede por debajo del mínimo: juntar filas impediría citar la celda exacta. El padre reúne filas consecutivas de la región hasta el objetivo del padre, con los encabezados en `columns`, y nunca cruza de región. Se toma la fila de encabezado que identifica el bundle. Las celdas con contenido se escriben en orden de columna, una por línea, como `dirección encabezado = valor`. Se usa la letra de columna cuando falta el encabezado. El intervalo de la cita cubre el valor y `cell_range` identifica la celda. La dirección y la etiqueta son contexto de lectura. Si solo se conoce la región, se omite la dirección y se entrega la cita con precisión `span`. Si una fila supera el tope del hijo, se divide primero por celdas. Para una celda sobredimensionada se lleva el encabezado a `columns` y se divide el valor según la sección 4. Una fila vacía conserva su posición de origen sin producir un fragmento.

El valor mostrado procede del CSV o del bloque de la región. `cell_record` conserva, si existen, fórmula, valor almacenado, valor mostrado, formato y rango combinado. Una fórmula sin valor almacenado puede citarse como expresión literal cuando el bundle la identifica. El segmentador nunca la evalúa. Las estadísticas de la región, los gráficos sin una tabla identificable y los comentarios de revisión quedan fuera de la selección tabular. Las regiones y hojas ocultas por el estado `hidden` o `veryHidden` de su hoja se registran como excluidas.

En una hoja solo aportan texto las regiones marcadas: el resumen generado, las listas de fórmulas, los gráficos, las celdas combinadas y los enlaces a regiones con concepto propio son navegación, y sus encabezados de nivel 2 quedan como contexto en `headings` de las filas que introducen. En una tabla Markdown, la columna `Fila` da el número de fila y las demás corresponden, en orden, a las columnas del localizador desde su esquina; sin `Fila`, la cita es `span` y la línea omite la dirección. En una lista, cada elemento `A10: valor` es una celda, etiquetada con su letra de columna. En `Sheet Region`, el CSV debe tener tantas filas como el rango; la fila de encabezado es la que declara el concepto («encabezado en la fila N» o «Encabezado detectado en la fila N»), los encabezados salen de su esquema y las filas anteriores no son datos. Si falta el CSV enlazado, si no se puede leer o si su altura no coincide con el rango, el bundle se rechaza con `422 invalid_bundle`. Una región sin filas de datos con contenido recibe `no_text`.

En `ventas_trimestrales.xlsx`, la pregunta «¿Qué importe figura para el cacao en grano en la región Andina el 7 de junio de 2026?» se resuelve en la fila 250. Su hijo incluye fecha, región, producto e importe, y su padre, las filas vecinas de la misma región. La línea `F250 Importe = 777.75` cita el valor en `Detalle!F250`, con `span.id = region`, `span.range = A1:G301` y `cell_range = F250`. La fórmula registrada es `=D250*E250`. Así se puede abrir la celda exacta incluso si la búsqueda se hizo por producto y fecha. [Concepto de la región](../../examples/xlsx/esperado/muestras/ventas_trimestrales/contenido/hoja-002-region-01.md) · [Registros por celda](../../examples/xlsx/esperado/muestras/ventas_trimestrales/assets/hoja-002-region-01-celdas.jsonl)

## 6. Alcance y aceptación del primer MVP

La primera entrega comprende una operación HTTP, los perfiles de entrada con la misma estructura, una estrategia con dos topes configurables y los cuatro formatos. Su resultado se puede inspeccionar y comprobar antes de elegir un motor de búsqueda. La generación de embeddings, la indexación, la recuperación y la selección de la versión vigente corresponden a etapas posteriores. El MVP usa los recursos y las transcripciones que ya produjo OKF.

| Prueba de aceptación | Resultado exigido |
| --- | --- |
| Contrato con el productor | Convertir los 32 documentos públicos de ejemplo y enviar los ZIP publicados. Las carpetas `esperado/` sirven de referencia normalizada. Para cada resultado, el número de líneas de `parents.jsonl` y de `chunks.jsonl` coincide con su total y con la suma por unidad, y cada `parent_id` de un hijo resuelve a un padre de la misma unidad. El 100 % de las citas de padres e hijos resuelve al original y a un intervalo UTF-8 válido de su texto. |
| PDF | Al convertir `informe_tecnico` con la configuración de la referencia (OCR desactivado), el registro de ejemplo de la sección 2 reproduce el texto, la caja de `u-2` y su identificador. Una prueba con un bloque de dos páginas conserva ambas cajas tras el corte. Un escaneo exclusivamente visual con cero texto elegible produce cero fragmentos. |
| DOCX | En `guia_tecnica`, el pasaje sobre `F_1` resuelve a `b-7` en «Fundamentos». En `informe_revisado`, la nota al pie sale separada y la frase eliminada en las revisiones queda fuera del cuerpo buscable. |
| PPTX | En `rich`, la ecuación `E=mc^2+a/b` cita la forma 4 de la diapositiva 1. En `multiple`, las notas conservan el canal `speaker_notes` y la diapositiva oculta figura en el manifiesto con cero fragmentos. |
| XLSX | En `ventas_trimestrales` se representan las 300 filas de datos de «Detalle» una vez cada una. En la fila 250, el valor `777.75` resuelve a `F250` y conserva su fórmula. Las diez filas de la vista previa no generan duplicados. |
| Reprocesamiento y acceso | Dos peticiones simultáneas con el mismo ZIP dan los mismos identificadores y registros. Dos entradas con el mismo `conversion_id` y distintos permisos conservan ambas asociaciones. Dos salidas OCR diferentes que declaran `reproducible: false` tienen `result_id` diferentes. |
| Degradación y errores | Un `partial` válido, como `libro_con_perdidas`, conserva el informe y el estado en cada fragmento. Un marcador roto, una huella errónea o un CSV obligatorio ausente producen `422` sin artefacto. Las entradas válidas sin texto generan un manifiesto y cero líneas. |
| Topes y configuración | Con los valores por defecto, ningún padre supera 2000 tokens ni ningún hijo 256, y el ejemplo de la sección 2 reproduce `strategy_sha256`, `parent_id` y `chunk_id`. Con `OKF_SEG_PARENT_MAX_TOKENS=1000` y `OKF_SEG_CHILD_MAX_TOKENS=128` en un archivo de variables, la entrega respeta esos topes, los declara en `strategy_params` y cambia `strategy_sha256`, `result_id` y los identificadores. Un valor no entero o fuera de rango impide arrancar. Los hijos de cada padre cubren su texto citable sin solaparse. |
| Texto para el embedding | Cada `embed_text` termina en el `text` de su hijo y su contexto respeta el límite del paso 8. En `guia_tecnica`, el hijo del pasaje sobre `F_1` antepone el título del documento y la ruta hasta «Fundamentos». Una prueba con una ruta de títulos que excede el límite conserva el título más cercano al hijo. Una tabla de prueba dividida en tres hijos da `columns` con su cabecera a los dos últimos, y ninguno la repite en `text`. Ninguna cita apunta al contexto. |
| Límites y fidelidad | Al cortar prosa con acentos, una lista, código con sangría o una celda larga, se conserva todo su contenido sustantivo y se puede volver al bloque o celda de cada parte. |

El criterio de cierre es que un consumidor pueda leer el resultado con este contrato y llegar desde el texto recuperable hasta la evidencia en cada formato. La calidad del ranking se medirá cuando exista un índice que consuma estos fragmentos.
