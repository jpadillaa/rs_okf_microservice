//! Citas de bloques DOCX y formas PPTX (plan 5, SEG4).
use okf_bundle::Limits;
use okf_segmenter::config::Caps;
use serde_json::Value;
use std::{fs, io::Read, path::Path};
use zip::ZipArchive;

const LIMITS: Limits = Limits {
    entries: 4096,
    entry_bytes: 128 << 20,
    total_bytes: 512 << 20,
};

struct Out {
    manifest: Value,
    chunks: Vec<Value>,
    parents: Vec<Value>,
}

fn segment(example: &str) -> Out {
    let tmp = tempfile::tempdir().unwrap();
    let input =
        okf_microservice::convert_for_tests(&Path::new("../../examples").join(example), tmp.path())
            .unwrap();
    let out = tmp.path().join("salida.zip");
    okf_segmenter::segment(&input, &out, &Caps::default(), LIMITS)
        .unwrap_or_else(|e| panic!("{example}: {e}"));
    let mut z = ZipArchive::new(fs::File::open(&out).unwrap()).unwrap();
    let mut read = |name: &str| {
        let mut s = String::new();
        z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
        s
    };
    let lines = |s: String| -> Vec<Value> {
        s.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    Out {
        manifest: serde_json::from_str(&read("manifest.json")).unwrap(),
        chunks: lines(read("chunks.jsonl")),
        parents: lines(read("parents.jsonl")),
    }
}

fn containing<'a>(chunks: &'a [Value], needle: &str) -> Vec<&'a Value> {
    chunks
        .iter()
        .filter(|c| c["text"].as_str().unwrap().contains(needle))
        .collect()
}

fn notices(manifest: &Value) -> Vec<String> {
    manifest["units"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|u| u["notices"].as_array().unwrap().clone())
        .map(|n| n["code"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn docx_passage_resolves_to_its_block_under_its_heading() {
    let out = segment("docx/muestras/guia_tecnica.docx");
    let hits = containing(&out.chunks, "F_1=(2PR)/(P+R)");
    assert_eq!(hits.len(), 1);
    let c = hits[0];
    let text = c["text"].as_str().unwrap();
    let cite = c["citations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| {
            let (a, b) = (
                x["start_byte"].as_u64().unwrap() as usize,
                x["end_byte"].as_u64().unwrap() as usize,
            );
            text[a..b].contains("F_1=(2PR)/(P+R)")
        })
        .unwrap();
    assert_eq!(cite["span"]["id"], "b-7");
    assert_eq!(cite["span"]["kind"], "docx_blocks");
    assert_eq!(cite["precision"], "span");
    assert_eq!(c["headings"][0], "Fundamentos");
    let embed = c["embed_text"].as_str().unwrap();
    assert!(
        embed.starts_with("Guía técnica de indexación vectorial\nFundamentos\n\n"),
        "{embed}"
    );
}

#[test]
fn docx_notes_go_to_their_channel_and_revision_material_is_excluded() {
    let out = segment("docx/muestras/informe_revisado.docx");
    let all = |c: &[Value]| -> String {
        c.iter()
            .map(|x| x["text"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let text = all(&out.chunks) + &all(&out.parents);
    // La vista final: sin lo eliminado, lo oculto ni los comentarios.
    for absent in [
        "cuarenta y dos",
        "Nota interna: repetir el muestreo",
        "¿Por qué se excluyen?",
        "Comentarios de revisión",
        "Revisiones pendientes",
        "Notas al pie",
    ] {
        assert!(!text.contains(absent), "{absent}");
    }
    assert!(text.contains("cuarenta y cinco"));
    assert!(
        notices(&out.manifest)
            .iter()
            .any(|n| n == "excluded_by_policy")
    );
    // La nota sale en su canal y cita el bloque de su llamada.
    let note = containing(&out.chunks, "Las preguntas se anonimizaron")[0];
    assert_eq!(note["channel"], "footnote");
    assert!(!note["text"].as_str().unwrap().contains("[nota 1]"));
    let body = out
        .chunks
        .iter()
        .find(|c| c["channel"] == "main" && c["text"].as_str().unwrap().contains("[nota 1]"))
        .unwrap();
    let call_span = body["citations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| {
            let t = body["text"].as_str().unwrap();
            t[x["start_byte"].as_u64().unwrap() as usize..x["end_byte"].as_u64().unwrap() as usize]
                .contains("[nota 1]")
        })
        .unwrap();
    assert_eq!(note["citations"][0]["span"], call_span["span"]);
    assert_eq!(note["citations"][0]["precision"], "span");
    assert_eq!(note["headings"].as_array().unwrap().len(), 1);
    // La nota final también.
    let endnote = containing(&out.chunks, "Foro del curso MISW4411")[0];
    assert_eq!(endnote["channel"], "footnote");
}

#[test]
fn docx_list_with_a_shared_marker_keeps_its_interval() {
    let out = segment("docx/muestras/formato_directo.docx");
    let c = containing(&out.chunks, "Solicite la autorización con dos días")[0];
    let span = c["citations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| &x["span"])
        .find(|s| s["id"] == "b-5-9")
        .unwrap();
    assert_eq!(
        (span["from"].as_u64(), span["to"].as_u64()),
        (Some(5), Some(9))
    );
}

#[test]
fn pptx_shape_citation_keeps_its_geometry() {
    let out = segment("pptx/rich.pptx");
    let c = containing(&out.chunks, "E=mc^2+a/b")[0];
    let text = c["text"].as_str().unwrap();
    let cite = c["citations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| {
            text[x["start_byte"].as_u64().unwrap() as usize
                ..x["end_byte"].as_u64().unwrap() as usize]
                .contains("E=mc^2+a/b")
        })
        .unwrap();
    let span = &cite["span"];
    assert_eq!(span["kind"], "pptx_shape");
    assert_eq!(span["slide_index"], 1);
    assert_eq!(span["shape_id"], 4);
    for k in ["x", "y", "cx", "cy"] {
        assert!(span[k].is_u64(), "{k}");
    }
    let all: String = out
        .chunks
        .iter()
        .map(|c| c["text"].as_str().unwrap())
        .collect();
    for absent in [
        "Contenido",
        "Vista de la diapositiva",
        "Revisar la cifra de la ecuación",
    ] {
        assert!(!all.contains(absent), "{absent}");
    }
}

#[test]
fn pptx_notes_and_hidden_slides() {
    let out = segment("pptx/multiple.pptx");
    let notes = containing(&out.chunks, "Presenter notes kept separately")[0];
    assert_eq!(notes["channel"], "speaker_notes");
    let span = &notes["citations"][0]["span"];
    // Sin forma propia, la nota cita la diapositiva y no hereda la forma anterior.
    assert_eq!(span["kind"], "pptx_slide");
    assert_eq!(notes["citations"][0]["precision"], "unit");
    let units = out.manifest["units"].as_array().unwrap();
    let hidden = &units[2];
    assert_eq!(hidden["chunk_count"], 0);
    assert_eq!(hidden["notices"][0]["code"], "excluded_by_policy");
    assert!(
        !out.chunks
            .iter()
            .any(|c| c["text"].as_str().unwrap().contains("alpha"))
    );
}

fn citation_at<'a>(chunk: &'a Value, needle: &str) -> &'a Value {
    let text = chunk["text"].as_str().unwrap();
    chunk["citations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| {
            let (a, b) = (
                x["start_byte"].as_u64().unwrap() as usize,
                x["end_byte"].as_u64().unwrap() as usize,
            );
            &text[a..b] == needle
        })
        .unwrap_or_else(|| panic!("sin cita para {needle}"))
}

#[test]
fn xlsx_region_rows_cite_their_cells() {
    let out = segment("xlsx/muestras/ventas_trimestrales.xlsx");
    let units = out.manifest["units"].as_array().unwrap();
    let region = units
        .iter()
        .find(|u| {
            u["unit_id"]
                .as_str()
                .unwrap()
                .ends_with("/contenido/hoja-002-region-01.md")
        })
        .unwrap();
    let unit_id = region["unit_id"].as_str().unwrap();
    let rows: Vec<&Value> = out
        .chunks
        .iter()
        .filter(|c| c["unit_id"] == unit_id)
        .collect();
    // Las 300 filas de datos, una vez cada una y en orden; la muestra no se duplica.
    assert_eq!(rows.len(), 300);
    for (i, c) in rows.iter().enumerate() {
        let first = format!("A{} Fecha = ", i + 2);
        assert!(
            c["text"].as_str().unwrap().starts_with(&first),
            "fila {}",
            i + 2
        );
    }
    assert!(
        !out.chunks
            .iter()
            .any(|c| c["text"].as_str().unwrap().contains("| 2 |"))
    );
    let row = rows[248];
    let text = row["text"].as_str().unwrap();
    assert_eq!(&text[140..146], "777.75");
    assert!(
        text.contains("A250 Fecha = 2026-06-07") && text.contains("C250 Producto = Cacao en grano")
    );
    let cite = citation_at(row, "777.75");
    assert_eq!(
        (cite["start_byte"].as_u64(), cite["end_byte"].as_u64()),
        (Some(140), Some(146))
    );
    assert_eq!(cite["precision"], "cell");
    assert_eq!(cite["cell_range"], "F250");
    assert_eq!(cite["span"]["id"], "region");
    assert_eq!(cite["span"]["range"], "A1:G301");
    assert_eq!(cite["cell_record"]["formula"], "=D250*E250");
    // El padre reúne filas vecinas de la región, con los encabezados en columns.
    let parent = out
        .parents
        .iter()
        .find(|p| p["parent_id"] == row["parent_id"])
        .unwrap();
    assert!(parent["text"].as_str().unwrap().contains("A249 Fecha"));
    assert_eq!(parent["columns"][5], "Importe");
    assert!(
        out.parents
            .iter()
            .filter(|p| p["unit_id"] == unit_id)
            .all(|p| p["text"].as_str().unwrap().starts_with('A'))
    );
}

#[test]
fn xlsx_small_regions_hidden_sheets_and_lists() {
    let out = segment("xlsx/muestras/ventas_trimestrales.xlsx");
    let units = out.manifest["units"].as_array().unwrap();
    let hidden = units
        .iter()
        .find(|u| {
            u["unit_id"]
                .as_str()
                .unwrap()
                .ends_with("/contenido/hoja-003.md")
        })
        .unwrap();
    assert_eq!(hidden["chunk_count"], 0);
    assert_eq!(hidden["notices"][0]["code"], "excluded_by_policy");
    let all: String = out
        .chunks
        .iter()
        .map(|c| c["text"].as_str().unwrap())
        .collect();
    for absent in [
        "Tasa de cambio objetivo",
        "Gráfico 1",
        "=E4/B4-1",
        "Hoja 1 de 4",
    ] {
        assert!(!all.contains(absent), "{absent}");
    }
    // Tabla pequeña: la fila real de la columna Fila y la columna del rango.
    let andina = containing(&out.chunks, "A4 Región = Andina")[0];
    let cite = citation_at(andina, "140250");
    assert_eq!(cite["cell_range"], "E4");
    assert_eq!(cite["span"]["id"], "r-1");
    assert_eq!(andina["headings"][1], "Resumen de ventas 2026 (A1:F8)");
    // Lista: la dirección explícita.
    let fuente = containing(&out.chunks, "A10 A = Fuente:")[0];
    assert_eq!(
        citation_at(
            fuente,
            "Fuente: sistema comercial, corte al 15 de octubre de 2026."
        )["cell_range"],
        "A10"
    );
    // Las dos regiones de la hoja no comparten padre.
    assert_ne!(andina["parent_id"], fuente["parent_id"]);
}

#[test]
fn xlsx_partial_source_keeps_its_report_and_status() {
    let out = segment("xlsx/muestras/libro_con_perdidas.xlsx");
    assert_eq!(out.manifest["source_status"], "partial");
}

#[test]
fn xlsx_region_without_its_csv_is_an_invalid_bundle() {
    let tmp = tempfile::tempdir().unwrap();
    let input = okf_microservice::convert_for_tests(
        Path::new("../../examples/xlsx/muestras/ventas_trimestrales.xlsx"),
        tmp.path(),
    )
    .unwrap();
    let mut src = ZipArchive::new(fs::File::open(&input).unwrap()).unwrap();
    let broken = tmp.path().join("sin-csv.zip");
    let mut w = zip::ZipWriter::new(fs::File::create(&broken).unwrap());
    for i in 0..src.len() {
        let f = src.by_index(i).unwrap();
        if f.name().unwrap().ends_with("hoja-002-region-01.csv") {
            continue;
        }
        w.raw_copy_file(f).unwrap();
    }
    w.finish().unwrap();
    let out = tmp.path().join("salida.zip");
    match okf_segmenter::segment(&broken, &out, &Caps::default(), LIMITS) {
        Err(okf_segmenter::Failure::Refused(r)) => {
            assert_eq!(r.code, okf_segmenter::admission::Code::InvalidBundle, "{r}")
        }
        other => panic!("se esperaba invalid_bundle: {other:?}"),
    }
    assert!(!out.exists());
}
