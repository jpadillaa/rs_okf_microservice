# Arquitectura técnica del indexador para RAG con Milvus

**Diseño propuesto · 24 de diciembre de 2026 · sin implementar**

Este documento describe cómo guardar y buscar los fragmentos del segmentador en Milvus conservando la jerarquía del bundle OKF. No existe código del indexador: los fragmentos de Python son orientativos y no se han ejecutado. El diseño se contrastó con la documentación de Milvus 3.0.8 (sección 11). [Especificación del segmentador](../especificacion/SEGMENTACION_PARA_RAG.md) · [Arquitectura del segmentador](ARQUITECTURA_TECNICA_SEGMENTACION_PARA_RAG.md)

## 1. Decisiones

| Decisión | Motivo |
| --- | --- |
| Milvus guarda los **hijos** con sus vectores y los metadatos que filtran o agrupan. | Son los textos pequeños que se comparan con la consulta. |
| PostgreSQL guarda la **jerarquía completa**, los textos, las citas, los permisos y la versión vigente. | Se leen por identificador y necesitan transacciones. Es la fuente de verdad: Milvus se puede reconstruir desde ahí. |
| El **área** es la *partition key* y una búsqueda puede abarcar varias. | Es la separación principal de los documentos. |
| El **proyecto** es un metadato opcional. | Afina la búsqueda dentro de una o varias áreas. |
| Los **permisos** son un filtro obligatorio, distinto del área. | Pertenecer a un área no da acceso a todos sus documentos, y un documento puede compartirse con otras. |
| La búsqueda es **híbrida**: vector denso y BM25. | El vector encuentra significados; BM25, códigos, nombres y cifras exactas. |

## 2. Recorrido

```mermaid
flowchart LR
    accTitle: Indexación y búsqueda de los fragmentos
    accDescr: El indexador recibe el resultado del segmentador, guarda la jerarquía en PostgreSQL y los hijos en Milvus. El buscador filtra y busca en Milvus, comprueba permisos y vigencia en PostgreSQL y entrega padres con citas.
    Z["ZIP del segmentador y bundle OKF"] --> X["Indexador"]
    X -->|"Documentos, conceptos, padres, hijos y citas"| P[("PostgreSQL")]
    X -->|"Hijos, vectores y metadatos"| M[("Milvus")]
    Q["Pregunta y grupos del usuario"] --> B["Buscador"]
    B -->|"Filtro y búsqueda híbrida"| M
    B -->|"Permisos, vigencia, padres y citas"| P
    B --> R["Contexto citable para el modelo"]
    classDef ext fill:#DBEAFE,stroke:#2563EB,color:#1E3A8A,stroke-width:2px;
    classDef process fill:#EDE9FE,stroke:#7C3AED,color:#4C1D95,stroke-width:2px;
    classDef result fill:#CCFBF1,stroke:#0F766E,color:#134E4A,stroke-width:2px;
    class Z,Q ext;
    class X,B,P,M process;
    class R result;
    linkStyle default stroke:#64748B,stroke-width:2px;
```

El indexador y el buscador son componentes nuevos. El conversor y el segmentador no cambian ni acceden a estas bases.

## 3. Jerarquía

```text
Área                        area_id
└── Documento               document_key, proyecto_id
    └── Versión             result_id
        └── Concepto        unit_id: sección, diapositiva, hoja o región
            ├── parent, previous, next
            └── Padre       parent_id: contexto para el modelo
                └── Hijo    chunk_id: lo que se busca
                    └── Cita    página, bloque, forma o celda
```

| Nivel | Milvus | PostgreSQL | Archivos |
| --- | --- | --- | --- |
| Área y proyecto | `area_id`, `proyecto_id` | Catálogo con el nombre visible | |
| Documento y versión | Metadatos del hijo | Título, permisos y versión vigente | ZIP del bundle, con el original |
| Concepto | Metadatos del hijo | Árbol con `parent`, `previous` y `next` | |
| Padre | Solo `parent_pk` | Texto y citas | |
| Hijo | Vectores, `embed_text` y metadatos | Texto y citas | |

El bundle debe conservarse mientras haya citas que resolver, como pide el contrato del segmentador.

## 4. Organización en Milvus

| Nivel de Milvus | Uso |
| --- | --- |
| *Database* | Un entorno: pruebas o producción. |
| Colección | Una por modelo de embeddings y estrategia de segmentación, por ejemplo `okf_hijos_bgem3_e2`. |
| Alias | `okf_hijos`, el nombre que usa el buscador. Apunta a la colección activa. |
| *Partition key* | `area_id`. |

- **Sin particiones por documento, formato o nivel jerárquico.** El número de particiones manuales está limitado a 1024 y esas divisiones funcionan como filtros.
- **La *partition key* no aísla por completo.** Varias áreas pueden compartir una partición física, así que el filtro de área lo pone siempre el servidor.
- **`partitionkey.isolation` queda desactivado.** Está pensado para filtrar por un solo valor y aquí se buscan varias áreas a la vez.
- Se empieza con las 16 particiones por defecto. El número se fija al crear la colección.

## 5. Esquema de la colección

| Grupo | Campo | Tipo | Origen |
| --- | --- | --- | --- |
| Identidad | `pk` | VARCHAR, clave primaria | Calculado (sección 6) |
| | `parent_pk` | VARCHAR | Calculado (sección 6) |
| | `document_key`, `result_id` | VARCHAR | `manifest.json` |
| | `unit_id`, `ordinal` | VARCHAR, INT64 | `chunks.jsonl` |
| Ámbito | `area_id` | VARCHAR, *partition key* | Quien sube el documento |
| | `proyecto_id` | VARCHAR, admite nulo | Quien sube el documento |
| Acceso y vigencia | `grupos` | ARRAY de VARCHAR | Traducción de `access` (sección 8) |
| | `vigente` | BOOL | Indexador |
| Estructura | `tipo_concepto` | VARCHAR | `type` del concepto en el bundle |
| | `ruta` | ARRAY de VARCHAR | `headings` |
| Ubicación | `formato` | VARCHAR | `manifest.json` |
| | `hoja` | VARCHAR, admite nulo | `span.sheet`, solo XLSX |
| | `pos_desde`, `pos_hasta` | INT64, admiten nulo | Mínimo y máximo de las citas: página, bloque, diapositiva o fila |
| Calidad | `channel`, `flags`, `source_status` | VARCHAR, ARRAY, VARCHAR | `chunks.jsonl` |
| Búsqueda | `embed_text` | VARCHAR con analizador | `chunks.jsonl` |
| | `denso` | FLOAT_VECTOR | Modelo de embeddings |
| | `bm25` | SPARSE_FLOAT_VECTOR | Lo calcula Milvus a partir de `embed_text` |

**Solo se vectoriza `embed_text`,** que ya lleva delante el título del documento, la ruta de títulos y las columnas. Los identificadores, los permisos y las fechas son filtros y no entran en el embedding.

```python
from pymilvus import DataType, Function, FunctionType, MilvusClient

client = MilvusClient(uri="http://127.0.0.1:19530")
s = client.create_schema(auto_id=False)

s.add_field("pk", DataType.VARCHAR, max_length=64, is_primary=True)
s.add_field("parent_pk", DataType.VARCHAR, max_length=64)
s.add_field("document_key", DataType.VARCHAR, max_length=256)
s.add_field("result_id", DataType.VARCHAR, max_length=64)
s.add_field("unit_id", DataType.VARCHAR, max_length=512)
s.add_field("ordinal", DataType.INT64)

s.add_field("area_id", DataType.VARCHAR, max_length=64, is_partition_key=True)
s.add_field("proyecto_id", DataType.VARCHAR, max_length=64, nullable=True)
s.add_field("grupos", DataType.ARRAY, element_type=DataType.VARCHAR,
            max_capacity=64, max_length=128)
s.add_field("vigente", DataType.BOOL)

s.add_field("tipo_concepto", DataType.VARCHAR, max_length=32)
s.add_field("ruta", DataType.ARRAY, element_type=DataType.VARCHAR,
            max_capacity=16, max_length=1024)
s.add_field("formato", DataType.VARCHAR, max_length=8)
s.add_field("hoja", DataType.VARCHAR, max_length=128, nullable=True)
s.add_field("pos_desde", DataType.INT64, nullable=True)
s.add_field("pos_hasta", DataType.INT64, nullable=True)
s.add_field("channel", DataType.VARCHAR, max_length=32)
s.add_field("flags", DataType.ARRAY, element_type=DataType.VARCHAR,
            max_capacity=8, max_length=32)
s.add_field("source_status", DataType.VARCHAR, max_length=16)

s.add_field("embed_text", DataType.VARCHAR, max_length=16384,
            enable_analyzer=True, analyzer_params={
                "tokenizer": "standard",
                "filter": ["lowercase",
                           {"type": "stop", "stop_words": ["_spanish_"]},
                           {"type": "stemmer", "language": "spanish"},
                           "asciifolding"]})
s.add_field("denso", DataType.FLOAT_VECTOR, dim=1024)
s.add_field("bm25", DataType.SPARSE_FLOAT_VECTOR)
s.add_function(Function(name="bm25_fn", function_type=FunctionType.BM25,
                        input_field_names=["embed_text"],
                        output_field_names=["bm25"]))

idx = client.prepare_index_params()
idx.add_index("denso", index_type="HNSW", metric_type="COSINE",
              params={"M": 16, "efConstruction": 200})
idx.add_index("bm25", index_type="SPARSE_INVERTED_INDEX", metric_type="BM25")
for campo in ("area_id", "proyecto_id", "document_key", "result_id", "grupos"):
    idx.add_index(campo, index_type="INVERTED")

client.create_collection("okf_hijos_bgem3_e2", schema=s, index_params=idx)
client.create_alias(collection_name="okf_hijos_bgem3_e2", alias="okf_hijos")
```

- **Longitudes.** La documentación expresa en bytes el límite de VARCHAR. Un valor demasiado largo en un identificador, en `embed_text` o en `grupos` detiene la carga del documento con un error; no se recorta. En `ruta`, que solo sirve para filtrar, un título largo sí puede recortarse.
- **Analizador.** Milvus no trae uno para español, así que se compone. Las tildes se quitan al final para que las palabras vacías y las raíces se reconozcan antes con su ortografía. El orden se comprueba con `run_analyzer` antes de cargar datos.
- **Modelo.** El punto de partida es BGE-M3: multilingüe, 1024 dimensiones, hasta 8192 tokens y sin prefijo en las consultas. `embed_text` tiene hasta 384 tokens de `cl100k_base` con los topes por defecto; otro modelo puede contar más. Se usa el mismo modelo para indexar y para preguntar.

## 6. Identificadores

El contrato del segmentador pide guardar cada hijo bajo `(ámbito de origen, result_id, chunk_id)`. Aquí el ámbito es el área:

```text
pk        = SHA-256("okf-index-v1" || LF || area_id || LF || result_id || LF || chunk_id)
parent_pk = SHA-256("okf-index-v1" || LF || area_id || LF || result_id || LF || parent_id)
```

Son deterministas: repetir una carga escribe las mismas filas. `chunk_id` no basta como clave, porque puede repetirse en documentos con claves o permisos distintos.

`area_id` y `proyecto_id` son identificadores estables, no nombres. Cambiar el nombre visible solo afecta al catálogo.

## 7. Tablas de PostgreSQL

Usan una base propia del RAG, separada de la del conversor.

| Tabla | Contenido principal |
| --- | --- |
| `areas`, `proyectos` | Identificador y nombre visible. |
| `documentos` | `document_key`, área propietaria, proyecto y `result_id` vigente. |
| `documento_grupos` | Grupos que pueden ver cada documento. |
| `versiones` | `result_id`, `bundle_sha256`, `conversion_id`, `strategy_sha256`, estado y ruta del ZIP. |
| `conceptos` | `unit_id`, tipo, título, `parent`, `previous` y `next`. |
| `padres` | `parent_pk`, texto, títulos, canal y citas. |
| `hijos` | `pk`, `parent_pk`, texto y citas. |

El conversor admite documentos sin `document_key`. El indexador la exige, porque sin ella no puede relacionar dos versiones del mismo documento.

## 8. Permisos

1. `access` llega como JSON opaco. El indexador lo traduce a grupos con una regla propia del sistema de origen.
2. **Un documento sin `access` no se publica** hasta que alguien resuelve sus permisos. La ausencia significa política desconocida, no acceso libre.
3. Un documento tiene una sola área propietaria. Para compartirlo se añade el otro grupo a `grupos`; no se duplica en otra área.
4. Los permisos se comprueban dos veces: en el filtro de Milvus y en PostgreSQL al recuperar los padres. Así un retraso de Milvus no entrega contenido revocado.

## 9. Búsqueda

1. **Resolver las áreas.** El servidor obtiene de PostgreSQL las áreas con algún documento visible para los grupos del usuario y las cruza con las que este eligió. Sin elección, usa todas las visibles. **Si no queda ninguna, o el usuario no tiene grupos, responde sin consultar Milvus:** una lista vacía no es un filtro válido.
2. **Construir el filtro.** Lo escribe siempre el servidor con identificadores de su catálogo. El usuario no aporta expresiones.
3. **Buscar** en `denso` y `bm25` y combinar las dos listas con RRF.
4. **Verificar** en PostgreSQL el permiso, que `result_id` sea el vigente y que el área coincida con la del documento. Se descarta lo que no cumpla.
5. **Subir al padre.** Se recorren los hijos en orden y se conservan los primeros cinco padres distintos. Con el tope por defecto son como máximo unos 10 000 tokens.
6. **Ampliar si falta contexto.** Se siguen `previous` y `next`, o se pasa de una región a su hoja.
7. **Citar.** Cada hijo conduce a su página, bloque, forma o celda. `start_byte` y `end_byte` cuentan bytes UTF-8 de `text`, no caracteres ni posiciones de `embed_text`.

```python
from pymilvus import AnnSearchRequest

filtro = (
    'area_id in ["area-ti", "area-compras"] '
    "and vigente == true "
    'and ARRAY_CONTAINS_ANY(grupos, ["ti", "gerencia"])'
)
reqs = [
    AnnSearchRequest(data=[vector_pregunta], anns_field="denso",
                     param={"metric_type": "COSINE", "params": {"ef": 100}},
                     limit=50, expr=filtro),
    AnnSearchRequest(data=[pregunta], anns_field="bm25",
                     param={"metric_type": "BM25"}, limit=50, expr=filtro),
]
rrf = Function(name="rrf", input_field_names=[],
               function_type=FunctionType.RERANK,
               params={"reranker": "rrf", "k": 60})
hijos = client.hybrid_search(
    "okf_hijos", reqs=reqs, ranker=rrf, limit=50,
    output_fields=["parent_pk", "result_id", "document_key", "area_id"])
```

- **La agrupación por padre la hace el buscador.** La referencia de `hybrid_search` no documenta `group_by_field`, que sí existe en la búsqueda simple.
- **Las áreas compiten en una sola lista.** Un máximo de padres por área solo se añade si las pruebas muestran que un área grande desplaza a las demás.
- **Los filtros opcionales** son proyecto, formato, hoja, posición, canal y señales. Por ejemplo, `not ARRAY_CONTAINS(flags, "draft")` descarta borradores.
- **Las sumas y los totales** de una hoja de cálculo no se resuelven con esta búsqueda. Requieren consultar los datos tabulares.

## 10. Operaciones

**Publicar una versión nueva.** El orden evita que el documento desaparezca durante el cambio, sin depender de una transacción entre las dos bases:

1. Guardar la versión en PostgreSQL sin marcarla como vigente.
2. Insertar sus hijos en Milvus con `vigente = false` y comprobar que el recuento coincide con `chunk_count`.
3. Poner `vigente = true` en los hijos nuevos. Los anteriores siguen activos.
4. Cambiar el `result_id` vigente en una transacción de PostgreSQL. Desde ese momento, el paso 4 de la búsqueda acepta los nuevos y descarta los anteriores.
5. Borrar de Milvus los hijos de la versión anterior.

Si el proceso se interrumpe, se reanuda en el paso pendiente, que se registra en `versiones`. Las claves deterministas evitan duplicados. Una versión que ya es la vigente en PostgreSQL nunca se vuelve a insertar con `vigente = false`, porque el documento desaparecería de la búsqueda.

| Operación | Procedimiento |
| --- | --- |
| Cambiar permisos | Primero PostgreSQL y después `grupos` en Milvus. Una revocación vale desde el primer paso. |
| Mover un documento de área | Insertar sus hijos en Milvus con el área nueva, cambiar en una transacción de PostgreSQL el área y las claves de padres e hijos, y borrar de Milvus los anteriores. Cambian `pk` y `parent_pk`; los embeddings se reutilizan. La comprobación del área en la búsqueda evita resultados repetidos durante el cambio. |
| Cambiar de modelo, analizador, topes o estrategia | Cargar una colección nueva, evaluarla y reasignar el alias `okf_hijos`. La anterior se conserva hasta confirmar el cambio. |
| Retirar un documento | Quitarlo de PostgreSQL y borrar sus hijos de Milvus. |

La consistencia por defecto de Milvus es *Bounded staleness*: una búsqueda puede no ver los últimos cambios. La comprobación en PostgreSQL cubre los permisos y la vigencia. Para verificar una carga (paso 2) se usa `Strong`.

## 11. Verificación pendiente

**Comprobado en la documentación, sin ejecutar:** tipos de campo, función BM25, filtros de arrays, alias, límites y consistencia. Fuentes: [búsqueda de texto completo](https://milvus.io/docs/full-text-search.md), [búsqueda híbrida](https://milvus.io/docs/multi-vector-search.md), [*partition key*](https://milvus.io/docs/use-partition-key.md), [multitenencia](https://milvus.io/docs/multi_tenancy.md), [expresiones de filtro](https://milvus.io/docs/boolean.md), [alias](https://milvus.io/docs/manage-aliases.md), [límites](https://milvus.io/docs/limitations.md), [consistencia](https://milvus.io/docs/consistency.md) y [BGE-M3](https://huggingface.co/BAAI/bge-m3).

**Por comprobar con un prototipo:**

- El resultado del analizador con textos en español: tildes, plurales, siglas y códigos.
- La actualización parcial de `vigente` y `grupos` con `upsert`, sin volver a enviar los vectores.
- La interrupción de una publicación en cada paso, sin duplicados ni documentos desaparecidos.
- Que un usuario sin permiso no obtenga el documento por ninguna combinación de áreas y filtros.

**Calidad de la búsqueda.** Se preparan de 20 a 30 preguntas con su padre esperado, repartidas entre formatos y áreas. Se mide en cuántas aparece ese padre entre los cinco primeros y en qué posición, y se comparan el vector solo, BM25 solo y la búsqueda híbrida. Con ese resultado se decide si conviene cambiar el modelo, los topes de 2000 y 256 tokens o el corte de párrafos largos.

## 12. Decisiones abiertas

| Decisión | Quién la toma |
| --- | --- |
| Modelo de embeddings definitivo | Se decide con la evaluación de la sección 11. |
| Origen de los grupos de usuarios y regla para traducir `access` | El responsable del sistema de origen. |
| Quién asigna el área y el proyecto al subir un documento | El responsable de la ingesta. El conversor no tiene campos para ello. |
| Lenguaje del indexador y si vive en este repositorio | Al planificar la implementación. |

**Fuera de la primera versión:** una segunda colección con un vector por documento o sección, para preguntas amplias como «¿qué documentos tratan de migraciones?». Necesitaría resúmenes, porque las descripciones del bundle son el comienzo del texto o una frase automática. También queda fuera un *reranker* sobre los hijos recuperados.
