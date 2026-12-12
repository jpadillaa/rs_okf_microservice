# Exactitud del texto PDF

**10 de noviembre de 2026.** La [cobertura](COBERTURA_INDEPENDIENTE.md) compara bolsas de palabras: dice si una palabra llega al bundle, no si llega en su sitio. Un texto con las letras de dos líneas intercaladas, una tabla que parte una frase entre filas o un índice cuyas entradas se funden en una celda pueden conservar todas sus palabras y aprobarla. La completitud y la exactitud son los requisitos máximos de calidad, así que este documento fija cómo se mide la exactitud: el orden del texto y que no se mezcle. Como la cobertura, se mide fuera del servicio; la vista de conjunto y un diagrama del recorrido de `tools/exactitud.py` están en [Medición de la calidad del bundle](MEDICION_DE_CALIDAD.md).

## Métricas

`tools/exactitud.py` compara, página por página, la secuencia de palabras de una referencia con la de los bloques del bundle cuyo localizador (`pdf_pages`, del frontmatter o del archivo `block_spans`) cubre esa página. Los bloques van en el orden del Markdown, con el título de su concepto en la página donde empieza y el del documento (`titulo`). Las palabras se normalizan como en la cobertura (NFKC, casefold, letras y cifras). No cuentan como texto del original las notas marcadas con `<!-- okf-generated -->`, los rótulos de imágenes, el rótulo «Texto girado:», los marcadores ni los destinos de los enlaces.

| Métrica | Qué mide | Qué la baja |
| --- | --- | --- |
| Completitud | Palabras de la referencia presentes en la página del bundle. | Texto perdido. |
| Orden | De las palabras presentes, las que están en el orden de la referencia (subsecuencia común más larga). | Un bloque o una columna fuera de su sitio. |
| Orden interno | Lo mismo dentro de cada bloque, frente a la referencia de las páginas que ocupa, sin importar dónde está el bloque. Se cuenta en la primera página del bloque. | Un párrafo, una celda o una línea que mezcla texto de sitios distintos. |
| Contigüidad | Pares de palabras consecutivas de la referencia que el bundle conserva juntos. | Líneas o celdas intercaladas. |

**Estructura.** Con una referencia exacta que declara sus bloques, se mide además la estructura del documento, con el Markdown de los conceptos sin marcadores ni notas del conversor:

| Métrica | Qué mide |
| --- | --- |
| Encabezados | Encabezados de la referencia (el título y los demás) presentes como encabezados en el bundle, en orden. |
| Precisión de encabezados | Encabezados del bundle que lo son en la referencia; el `#` de un concepto que repite el título del documento no cuenta como otro. |
| Niveles | Pares de encabezados consecutivos con la misma relación de nivel (más profundo, igual o menos profundo) en la referencia y en el bundle. Los niveles absolutos dependen del nivel por el que se divide el documento y no se comparan. |
| Elementos de lista y numeración | Elementos de la referencia presentes como elementos de lista, en orden; en las listas ordenadas, con el mismo número. |
| Celdas y tablas falsas | Celdas de cada tabla de la referencia en su fila y columna de la tabla del bundle con más palabras en común (al menos la mitad), y tablas del bundle que no corresponden a ninguna de la referencia. |
| Líneas de código y sangría | Líneas de cada bloque de código presentes, en orden, en un bloque cercado del bundle, y con la misma sangría relativa al bloque. |

Con una referencia de algunas páginas, la estructura del bundle se toma solo de los bloques que empiezan en ellas.

La subsecuencia común más larga se calcula por bits (Hyyrö, 2004) en Python y por programación dinámica en Rust; ambas dan las mismas cifras en las muestras.

## Referencias

**Exactas.** `examples/pdf/exactitud/<grupo>/<nombre>.json` guarda el texto de cada página en orden de lectura: `{"document": ..., "source": ..., "pages": {"1": "texto…"}}`. Las de las muestras públicas las escribe `examples/pdf/create_samples.py` al dibujar cada PDF, así que son correctas por construcción y no cambian los bytes de los PDF. Omiten encabezados, pies y números de página, que el bundle registra una vez en `documento.md`. Colocan el texto girado al final de su página y la nota al pie detrás del párrafo que la llama, donde los pone la especificación. Las palabras partidas al final de línea se reúnen con la regla de la especificación. `escaneado_ocr.pdf` es la imagen de `informe_tecnico.pdf` y comparte su referencia, de modo que mide también el orden del texto que devuelve el OCR. `imagenes_con_texto.pdf` (perfil 1.18.0, `examples/pdf/create_scans.py`) es una página digital con dos capturas de las otras muestras, una tabla y un bloque de código, y un degradado sin texto; su referencia pone el texto de cada captura detrás del párrafo que la precede, donde lo escribe el OCR de imágenes, y mide así su completitud y su orden.

**Aproximadas.** Sin referencia exacta, la herramienta usa el texto de pdfium. Antes de comparar:
- reúne las palabras que pdfium parte al final de línea (con guion, guion suave o el U+0002 con que marca el guion que inserta);
- retira de la referencia las palabras ausentes que el bundle registra en `documento.md`, empezando por los bordes de la página;
- da por presente una palabra ausente de cuatro letras o más que aparece dentro del texto del bundle sin espacios.

pdfium sigue el flujo de contenido: deja los rótulos de una figura al final de la página y, en exportaciones como las de Canva, separa letras. Por eso su **orden** global no prueba un error. El **orden interno** y la **contigüidad**, que no dependen de dónde está cada bloque, sí son significativos.

Las referencias de las muestras declaran también sus bloques (`"blocks"`): título, encabezados con su nivel (1 para el más alto bajo el título), listas con sus rótulos, tablas por filas y código por líneas.

**Revisadas a mano (plan 4, Q2).** Para un original privado, `--draft DIR` escribe un borrador de referencia de algunas páginas: las difíciles por defecto (peor orden interno y contigüidad frente a pdfium y las que tienen tablas o código; `--count`) o las de `--pages`. Junto al borrador, `<nombre>.json`, quedan la vista de cada página y una hoja de revisión, `<nombre>-revision.md`, con el texto del borrador y el de pdfium. El borrador toma el texto y la estructura del bundle; un bloque que cruza páginas se reparte por la palabra que mejor separa su texto entre el de pdfium de cada página. Lleva `"reviewed": false` y la herramienta no mide con él, porque compararía el bundle consigo mismo. Una persona corrige el texto de cada página en orden de lectura y sus bloques mirando la vista, y pone `"reviewed": true`; después se mide con `--reference`. Las referencias de los originales privados se guardan en `datos_de_prueba/referencias/`, que no se versiona; la documentación las describe por su forma y sus cifras.

## Uso

```bash
uv run tools/exactitud.py examples/pdf/muestras/*.pdf
```

```bash
uv run tools/exactitud.py --bundle bundle.zip --reference revisada.json --json salida.json --worst 10 original.pdf
```

```bash
uv run tools/exactitud.py --draft datos_de_prueba/referencias --count 15 datos_de_prueba/original.pdf
```

Por defecto convierte con `target/release/okf-microservice` (`--binary` cambia el ejecutable) y la configuración del entorno: con `OKF_OCR_ENABLED=false` la muestra escaneada no tiene texto. Lista las peores páginas con el primer tramo en que el bundle se aparta de la referencia; `--json` guarda las cifras de cada página.

## Comprobación en las pruebas

`crates/okf-converter/src/exactness.rs` repite el cálculo con las referencias exactas, también el de estructura, y lo compara con `examples/exactitud-thresholds.json`: por documento y métrica, la cifra medida y un mínimo medio punto por debajo (sin bajar de cero); para las tablas falsas, un máximo. Se actualizan a mano como los de la cobertura. Regenerar los golden no los cambia. La muestra escaneada se convierte con el OCR si están los modelos (la CI los exige). Otra prueba comprueba que el cálculo detecta texto perdido, bloques reordenados y líneas intercaladas, y que ignora notas y rótulos del conversor.

## Línea base (perfil 1.17.0)

| Muestra pública (referencia exacta) | Completitud | Orden | Orden interno | Contigüidad |
| --- | ---: | ---: | ---: | ---: |
| `articulo_columnas.pdf` | 100 | 100 | 100 | 99,80 |
| `breve.pdf` | 100 | 100 | 100 | 100 |
| `escaneado_mixto.pdf` | 100 | 100 | 100 | 100 |
| `escaneado_ocr.pdf`, con OCR | 100 | 100 | 100 | 100 |
| `informe_tecnico.pdf` | 100 | 100 | 100 | 100 |
| `imagenes_con_texto.pdf`, con OCR (perfil 1.18.0) | 100 | 100 | 100 | 100 |
| `indice_columnas.pdf` (perfil 1.19.0) | 100 | 100 | 100 | 100 |
| `figura_diagrama.pdf` (perfil 1.20.0) | 100 | 100 | 100 | 100 |
| `rotulos_partidos.pdf` (perfil 1.21.0) | 100 | 100 | 100 | 100 |
| `contenido_breve.pdf` (perfil 1.23.0) | 100 | 100 | 100 | 100 |

Estructura, con las mismas muestras (perfil 1.17.0): `articulo_columnas`, `breve`, `escaneado_mixto` e `informe_tecnico` dan el 100 % en todas sus métricas y ninguna tabla falsa. La muestra escaneada con OCR, cuyo texto es exacto, no conserva su estructura: encabezados 85,71 %, niveles 60 %, elementos de lista 66,67 % y líneas de código 0 %. Los niveles salen de tamaños de letra medidos por la tinta, que varían entre líneas; un encabezado de tercer nivel y un elemento de lista no se reconocen como tales, y el OCR no distingue la fuente monoespaciada del código. Los mínimos fijan estas cifras para que no empeoren; su corrección corresponde al plan 4. `imagenes_con_texto` da el 100 % en encabezados, su precisión y sus niveles, sin tablas falsas; el texto de las capturas es un bloque de líneas y su referencia no le declara estructura. Sin el OCR de imágenes (perfil 1.17.0), su completitud era del 45,9 %: solo el título y los párrafos digitales.

En el artículo, la contigüidad pierde un par de palabras en el salto de la página 1 a la 2: la especificación coloca las afiliaciones detrás del párrafo que continúa en la página siguiente.

Con referencia aproximada (pdfium), antes (perfil 1.16.0) y después de los cambios de calidad del perfil 1.17.0:

| Original privado | Completitud | Orden interno | Contigüidad |
| --- | ---: | ---: | ---: |
| Artículo de 9 páginas | 99,22 → 99,22 | 99,17 → 99,17 | 94,05 → 93,87 |
| Presentación de 53 páginas | 99,41 → 99,41 | 97,94 → 97,98 | 89,96 → 90,15 |
| Cuaderno de 65 páginas | 99,94 → 99,94 | 94,19 → 94,19 | 91,31 → 91,31 |
| PDF de 346 páginas | 99,58 → 99,59 | 98,75 → 99,05 | 95,09 → 95,31 |
| 575 páginas con OCR previo | 99,93 → 99,94 | 99,74 → 99,74 | 99,24 → 99,25 |

En el PDF de 346 páginas mejoran 26 páginas: la contraportada con citas intercaladas pasa de 85 a 95 de contigüidad, y las páginas con rótulos de diagramas de 84 y 89 a 100 de orden interno. La métrica destapó además una regresión de esos mismos cambios: en el índice del libro, la regla que une filas de tabla que continúan su texto fundía entradas en minúscula («acknowledgments», «about this book») con sus páginas en romanos. Se corrigió antes de publicar el perfil: una fila con un número, en cifras o en romanos, o bajo uno, es una entrada propia. Otra página que parecía empeorar era una mejora mal atribuida: una lista ahora unida con su continuación se cuenta en su primera página.

## Referencias revisadas de los originales privados (plan 4, Q2)

Las 67 páginas de los siete originales privados con borrador se revisaron contra su vista el 13 de noviembre de 2026 (perfil 1.18.0) y se midieron con el OCR activo y cuatro hilos. La revisión la hizo un agente, no una persona; las páginas de texto corrido del artículo y de parte del documento de 13 páginas se compararon con pdfium por palabras, orden y bordes de página, sin leerlas línea a línea. Las cifras son una línea base; sus mínimos locales (medio punto por debajo, y un máximo para las tablas falsas) están en `datos_de_prueba/referencias/exactitud-thresholds.local.json`, que no se versiona.

| Original privado | Páginas revisadas | Palabras | Completitud | Orden | Orden interno | Contigüidad |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Escaneo de 1 página | 1 | 80 | 97,50 | 100,00 | 100,00 | 96,20 |
| Presentación de 53 páginas | 12 | 1 050 | 98,86 | 84,87 | 94,93 | 90,08 |
| Artículo de 9 páginas | 9 | 5 627 | 100,00 | 98,97 | 98,78 | 99,89 |
| Documento de 13 páginas | 8 | 2 136 | 99,81 | 99,53 | 99,35 | 99,06 |
| PDF de 346 páginas | 15 | 3 461 | 99,86 | 75,32 | 91,14 | 89,84 |
| Cuaderno de 65 páginas | 10 | 1 701 | 99,47 | 94,86 | 99,18 | 95,62 |
| PDF de 575 páginas con OCR previo | 12 | 2 105 | 96,86 | 98,09 | 97,91 | 92,93 |

Estructura:

| Original privado | Encabezados | Elementos de lista | Celdas de tabla | Tablas falsas | Líneas de código |
| --- | ---: | ---: | ---: | ---: | ---: |
| Escaneo de 1 página | 0 | - | - | 0 | - |
| Presentación de 53 páginas | - | 0 | 0 | 9 | - |
| Artículo de 9 páginas | 100 | 100 | 100 | 0 | - |
| Documento de 13 páginas | 100 | 100 | - | 0 | - |
| PDF de 346 páginas | 52,38 | - | 0 | 30 | 100 |
| Cuaderno de 65 páginas | 100 | - | 67,58 | 1 | - |
| PDF de 575 páginas con OCR previo | 0 | 40 | - | 0 | 31,63 |

Sin el OCR, el escaneo de una página da el 3,75 % de completitud; las medidas sin OCR no sirven para él. En el PDF de 575 páginas el OCR no cambia las cifras.

Lo que la revisión encontró, por forma y sin reproducir contenido:

- **Texto corrido y artículo:** completitud del 99,8 % al 100 % y estructura al 100 %. Los párrafos que cruzan de página salen unidos y su localizador cubre las dos páginas, con una caja en cada una, como pide la regla del perfil 1.17.0; la medición usa el bloque entero en cada página que cubre. Los borradores de `--draft` sí partían mal algunos de esos bloques (ponían el final de una página al inicio de la siguiente, en el artículo, el documento de 13 páginas, el PDF de 346 y el de 575); la revisión lo corrigió en las referencias.
- **Índices de dos columnas (PDF de 346 páginas):** las entradas de la columna izquierda y la derecha salen intercaladas y las letras de sección quedan dentro de tablas. Es la causa de las 30 tablas falsas y del orden del 75 %.
- **Diapositivas con diagramas y notas (presentación):** las notas adhesivas contiguas se funden en tablas línea a línea, dos capas de texto solapadas producen palabras mezcladas, y el texto de los diagramas llega en orden de fila entre columnas.
- **Capturas de código (PDF de 575 páginas):** el texto de las capturas lleva errores de OCR en el código, las comillas y los números; es la causa del 31,63 % de líneas de código.
- **Encabezados:** el título de un documento sin capa de texto o sin título visible se toma de los metadatos y no de la página, de ahí el 0 % en el escaneo y en el PDF de 575 páginas.
- **Formularios y tablas de seguimiento (cuaderno):** una palabra pegada a la siguiente en un formulario, una palabra en la celda equivocada de una tabla de cinco columnas y una tabla de trece columnas casi vacía.
- **Texto que el PDF contiene pero la vista no muestra:** dos diapositivas de la presentación traen palabras que no se ven. La referencia las deja fuera; que el contrato las conserve o no es una decisión pendiente.

Convenciones de las referencias: el texto dentro de imágenes cuenta; los errores de ortografía del autor se conservan; se omiten logotipos, números de página, encabezados corrientes y la navegación lateral; las palabras partidas por un salto de línea se reúnen; cada columna o bloque va seguido, no intercalado por filas; una tabla de contenido es una tabla de número, título y página, con una fila por entrada (también las subsecciones que el original separa con «■») y el número vacío en las que no lo tienen.

## Columnas de texto corrido (plan 4, Q3, perfil 1.19.0)

Un índice a dos columnas tiene sus líneas alineadas fila a fila y muchas son breves, así que la regla que distingue tablas de columnas lo tomaba por una tabla de dos columnas: intercalaba las entradas de la izquierda y la derecha y metía las letras de sección en las celdas. Desde el perfil 1.19.0, dos partes de texto corrido de ancho parecido cuyos bloques no empiezan a la vez se leen como columnas (especificación, §5): cada parte tiene al menos seis líneas y en la mitad o más una línea continúa la anterior; la más estrecha mide al menos el 60 % de la más ancha; y las líneas que abren un bloque tras un hueco no coinciden en las dos partes, como sí coinciden en las filas de una tabla.

La muestra `indice_columnas.pdf` (`create_samples.py`) es un índice de una página con letras de sección, entradas con su página y subentradas sangradas, y da el 100 % en todas sus métricas, con sus cuatro encabezados y ninguna tabla falsa. Una tabla de dos columnas con celdas de dos líneas y un hueco entre filas sigue siendo tabla (prueba `wrapped_two_column_table_keeps_its_rows`).

En los originales privados (OCR activo):

| Original privado | Orden | Orden interno | Contigüidad | Encabezados | Tablas falsas |
| --- | ---: | ---: | ---: | ---: | ---: |
| PDF de 346 páginas | 75,32 → 87,91 | 91,14 → 94,99 | 89,84 → 94,14 | 52,38 → 95,24 | 30 → 16 |
| Presentación de 53 páginas | 84,87 → 85,65 | 94,93 → 96,27 | 90,08 → 91,43 | - | 9 → 8 |

Los otros cinco originales no cambian. En la presentación mejoran dos diapositivas: dos notas de una cuadrícula de cuatro y la mitad derecha de un diagrama se leen ya como texto. Las tablas falsas que quedan salen de figuras y diagramas (13), tablas de contenido (5: el conversor solo reconstruye fragmentos de cada una, que no llegan a la mitad de sus palabras), diapositivas (8) y un formulario (1). Las entradas de un índice se escriben seguidas en un párrafo por sección, no una por línea.

## Figuras con pie (plan 4, Q3, perfil 1.20.0)

Los rótulos de un diagrama suelen estar alineados fila a fila, como las celdas de una tabla, y la maquetación los convertía en tablas Markdown. Desde el perfil 1.20.0, una zona que parece una tabla y tiene debajo un pie de figura numerado («Figure 1.1», «Figura 3», «Fig. 2»), sin texto corrido ni una imagen grande entre los dos, es una figura: sus rótulos se leen por columnas o celda a celda (especificación, §5). El pie se busca solo debajo y puede empezar en el margen, fuera de la zona; encima suele estar el párrafo que cita la figura.

La muestra `figura_diagrama.pdf` (`create_samples.py`) tiene un diagrama de tres columnas de cajas con su pie y, debajo, una tabla real con su título encima. Da el 100 % en todas sus métricas: el diagrama se lee columna a columna, la tabla conserva sus celdas y no hay tablas falsas. Las pruebas `a_captioned_figure_is_read_by_columns_not_as_a_table` y `a_grid_without_a_figure_caption_stays_a_table` cubren los dos casos. El pie y el título de la tabla salen unidos en un párrafo: dos líneas aisladas de la misma letra se unen, un comportamiento anterior a este cambio.

En los originales privados (OCR activo), el PDF de 346 páginas pasa de 16 a 9 tablas falsas, el orden del 87,91 % al 89,03 %, el orden interno del 94,99 % al 96,95 % y la contigüidad del 94,14 % al 94,83 %; los otros seis no cambian. Las figuras del libro con pie «Figure» dejan de ser tablas; queda una figura sin pie numerado (su título va encima), además de las tablas de contenido, las diapositivas y el formulario.

## Rótulos partidos en una sola fila (plan 4, Q3, perfil 1.21.0)

Un rótulo de diagrama que se parte en dos líneas, o una caja y un párrafo lado a lado, tienen sus líneas alineadas fila a fila y la maquetación los convertía en una tabla de una o dos filas. Desde el perfil 1.21.0, si las filas que quedan tras reunir las continuaciones son una sola, o cada una continúa el texto de la anterior y en cada columna las líneas se siguen con el interlineado normal (hasta 1,6 tamaños de letra), los rótulos son párrafos partidos en líneas y se escriben por columnas, no como tabla (especificación, §5). La segunda condición separa una tabla real de celdas en minúscula, donde cada fila deja un hueco mayor que el interlineado.

La muestra `rotulos_partidos.pdf` (`create_samples.py`) tiene tres rótulos de dos líneas en una fila, una pareja de rótulos partidos y, debajo, una tabla real de tres filas con su título: da el 100 % en todas sus métricas, los rótulos salen enteros y por columnas y la tabla conserva sus celdas. Las pruebas `a_wrapped_pair_of_labels_is_read_by_columns_not_as_a_table` y `a_single_row_of_labels_is_not_a_table` fallaban antes del cambio; `wrapped_two_column_table_keeps_its_rows` fija el límite.

En los originales privados (OCR activo): la presentación de 53 páginas pasa de 8 a 4 tablas falsas, con el orden del 85,65 % al 86,03 %, el orden interno del 96,27 % al 96,84 % y la contigüidad del 91,43 % al 92,10 %; el PDF de 346 páginas, de 9 a 5 tablas falsas, sin cambiar sus demás cifras; los otros cinco no cambian. En la presentación se resuelven las diapositivas de un diagrama de Venn, de una caja con un párrafo y dos de rótulos de un proceso; quedan una cuadrícula de notas adhesivas y una tabla de nueve filas que el conversor solo reconstruye en dos fragmentos.

## Espacios entre letras que se tocan (plan 4, Q3, perfil 1.22.0)

El plan 4 pedía unir las capitales separadas de su palabra («M ost») y suprimir el espacio que se inserta tras una ligadura («Th is»). Se buscaron las dos cosas en los seis originales privados con texto convertidos completos: no hay ninguna capital grande suelta (todas las coincidencias eran palabras como «A», «I» o «Y»). Sí hay un defecto de la capa de texto con el mismo aspecto, más extendido de lo que el plan suponía: un espacio escrito entre dos letras que parte una palabra, en el PDF de 346 páginas y en el libro de Python («Th is», «T his», «Th e», «co ding», «d elimiters», «de ﬁnition», «serv ing», «#F alse», «ab out») y en el encabezado de un artículo («C heng»).

Las letras del PDF se tocan y el espacio tiene anchura: la ligadura «Th» llega como «T», «h» y un espacio con la misma caja que la «h»; en «T each» el espacio mide más que el hueco real y la «e» empieza dentro de él. Desde el perfil 1.22.0, un espacio escrito entre dos letras o cifras no separa palabras si el hueco entre ellas no pasa de 0,03 tamaños de letra y el espacio mide más de 0,05, o si el hueco es menor que 0,15 y la letra siguiente solapa el espacio en medio tamaño o más (especificación, §5). Un espacio de ancho nulo y un espacio que cabe en un hueco real se conservan: la primera versión de la regla, que miraba solo el hueco, fundía «Artificial Intelligence» (espacio de ancho cero en una tabla) y «matches movie» (hueco real de 1,08), y las pruebas `a_zero_width_space_between_touching_letters_is_kept` y `a_narrow_space_that_fits_a_real_gap_keeps_the_words_apart` fijan esos límites. Las pruebas `a_ligature_expanded_with_a_space_over_its_own_box_is_one_word` y `a_space_that_overlaps_the_next_letter_is_not_a_word_break` reproducen la geometría real de «Th is» y «T each».

En los originales privados (OCR activo): el PDF de 346 páginas pasa del 99,86 % al 99,97 % de completitud y del 94,83 % al 94,98 % de contigüidad, con el orden del 89,03 % al 88,93 %; el libro de Python, del 96,86 % al 96,91 % de completitud, con el orden y el orden interno cinco centésimas por debajo; los otros cinco no cambian. Las muestras públicas no reproducen el defecto con el escritor de PDF de `create_samples.py` (los ajustes de interletraje positivos no generan el espacio), así que la guardia de regresión es el artículo reducido del corpus público: su encabezado «C heng et al.» se unifica con el de las demás páginas y los textos repetidos del informe bajan de 3 a 2. Entre los cambios restantes del texto convertido hay palabras que ya salían corruptas («inn re monologue») y siguen igual.

## Tablas de contenido (plan 4, Q3, perfil 1.23.0)

Las filas de un contenido salen bien ordenadas, con número, título y página en tres celdas, pero el número de página va pegado a cada título y cae a la distancia que deja su longitud: las columnas de dos filas vecinas se solapan, la detección de columnas las descarta y solo se formaban tablas donde dos filas casualmente no se solapaban (un fragmento de dos a cuatro filas por página). Desde el perfil 1.23.0, tres o más filas seguidas de número, título y página (o de título y página) se escriben como una tabla de contenido por el papel de cada celda y no por su posición (especificación, §5).

La regla solo se aplica si todas las filas con esa forma de la página están en una sola racha. Una primera versión sin esa condición empeoraba la medición: en una página de contenido detallada, los subapartados (varios por línea, separados por un cuadradito y partidos en dos líneas) interrumpen la racha, y cada tramo limpio se convertía en otra tabla que no coincidía con la referencia (las tablas falsas del PDF de 346 páginas subían de 5 a 11). La prueba `contents_runs_split_by_other_text_are_not_a_table` fija el límite; `contents_rows_with_trailing_page_numbers_form_a_table` y `contents_rows_without_numbers_keep_two_columns` reproducen el defecto.

La muestra `contenido_breve.pdf` (`create_samples.py`) es un contenido de ocho capítulos con la página tras cada título: sale como una tabla de ocho filas y da el 100 % en todas sus métricas, con las celdas correctas. En el PDF de 346 páginas, la página de contenido breve sale como una tabla completa de once filas que coincide con la referencia; las tablas falsas pasan de 5 a 4 y las celdas correctas, del 0 al 8,23 %. Los otros seis originales no cambian y ningún golden cambia de contenido.

No resuelve las páginas de contenido detalladas (cuatro en el PDF de 346 páginas): ahí hacen falta tres cosas más, que no caben en una regla de filas: partir los subapartados que comparten línea, reunir un título partido en dos líneas con su página, y unir los números de sección que la maquetación deja en una hoja aparte (por ejemplo «2.3», «2.4» y «2.5» juntos). Tampoco resuelve la tabla de celdas centradas de la presentación, cuyas filas con celdas de varias líneas dispersan el orden de lectura; haría falta usar las reglas dibujadas de la tabla, que hoy solo se usan en las exportaciones por diapositivas.

## Límites

- Las referencias exactas cubren cinco maquetaciones sintéticas y, de los originales reales, 67 páginas revisadas por un agente (sección anterior); el resto de sus páginas solo tiene referencia aproximada (pdfium).
- La estructura solo se mide con referencias exactas que declaran sus bloques: las muestras públicas y las referencias revisadas de originales privados. No mide el énfasis (negrita, cursiva), los enlaces ni las notas al pie.
- Una referencia fija una convención de lectura: notas al pie detrás de su párrafo, texto girado al final de su página. Si la especificación cambia una convención, sus referencias cambian con ella.
