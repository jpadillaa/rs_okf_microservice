//! Contrato de la entrega (plan 5, SEG2), comprobado por un lector independiente del
//! escritor y del verificador: recalcula las identidades con sus propias fórmulas y
//! revisa orden, ordinales, recuentos, padres, archivos e informe.
use okf_bundle::Limits;
use okf_segmenter::config::Caps;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use zip::ZipArchive;

const LIMITS: Limits = Limits {
    entries: 4096,
    entry_bytes: 128 << 20,
    total_bytes: 512 << 20,
};

fn h(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn hb(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn entry(path: &Path, name: &str) -> Vec<u8> {
    let mut z = ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    let mut out = Vec::new();
    z.by_name(name).unwrap().read_to_end(&mut out).unwrap();
    out
}

fn bundle(dir: &Path, example: &str) -> PathBuf {
    okf_microservice::convert_for_tests(&Path::new("../../examples").join(example), dir).unwrap()
}

struct Delivery {
    manifest: Value,
    parents: Vec<Value>,
    chunks: Vec<Value>,
}

/// Lector independiente de la entrega de `out` para el bundle `input`.
fn check(input: &Path, out: &Path, caps: Caps) -> Delivery {
    let z = ZipArchive::new(fs::File::open(out).unwrap()).unwrap();
    let names: Vec<String> = (0..z.len())
        .map(|i| z.name_for_index(i).unwrap().unwrap().into_owned())
        .collect();
    assert_eq!(
        names,
        [
            "manifest.json",
            "parents.jsonl",
            "chunks.jsonl",
            "conversion-report.md"
        ]
    );
    drop(z);
    assert_eq!(
        entry(out, "conversion-report.md"),
        entry(input, "conversion-report.md")
    );
    let manifest: Value = serde_json::from_slice(&entry(out, "manifest.json")).unwrap();
    let jsonl = |name: &str| -> Vec<Value> {
        String::from_utf8(entry(out, name))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let parents = jsonl("parents.jsonl");
    let chunks = jsonl("chunks.jsonl");

    let strategy = h(&format!(
        "okf-strategy-v1\nestructura-2\nparent_max_tokens={}\nchild_max_tokens={}",
        caps.parent_max, caps.child_max
    ));
    let bundle_sha = hb(&fs::read(input).unwrap());
    assert_eq!(manifest["strategy_sha256"], strategy.as_str());
    assert_eq!(manifest["bundle_sha256"], bundle_sha.as_str());
    assert_eq!(
        manifest["result_id"],
        h(&format!("okf-segmentation-v1\n{strategy}\n{bundle_sha}")).as_str()
    );
    assert_eq!(
        manifest["strategy_params"]["parent_max_tokens"],
        caps.parent_max
    );
    assert_eq!(
        manifest["strategy_params"]["child_max_tokens"],
        caps.child_max
    );
    assert_eq!(manifest["parent_count"], parents.len());
    assert_eq!(manifest["chunk_count"], chunks.len());

    let units = manifest["units"].as_array().unwrap();
    let order: HashMap<&str, usize> = units
        .iter()
        .enumerate()
        .map(|(i, u)| (u["unit_id"].as_str().unwrap(), i))
        .collect();
    let sum = |k: &str| units.iter().map(|u| u[k].as_u64().unwrap()).sum::<u64>();
    assert_eq!(sum("parent_count"), parents.len() as u64);
    assert_eq!(sum("chunk_count"), chunks.len() as u64);

    let mut by_id = HashMap::new();
    let mut seen: HashMap<&str, u64> = HashMap::new();
    let mut last = 0;
    for p in &parents {
        let unit = p["unit_id"].as_str().unwrap();
        assert!(order[unit] >= last);
        last = order[unit];
        let n = seen.entry(unit).or_default();
        *n += 1;
        assert_eq!(p["ordinal"], *n);
        let id = h(&format!("okf-parent-v1\n{strategy}\n{unit}\n{n}"));
        assert_eq!(p["parent_id"], id.as_str());
        assert_eq!(p["source_status"], manifest["source_status"]);
        by_id.insert(id, p);
    }
    let mut seen: HashMap<&str, u64> = HashMap::new();
    let mut last = 0;
    for c in &chunks {
        let unit = c["unit_id"].as_str().unwrap();
        assert!(order[unit] >= last);
        last = order[unit];
        let n = seen.entry(unit).or_default();
        *n += 1;
        assert_eq!(c["ordinal"], *n);
        let text = c["text"].as_str().unwrap();
        assert!(!text.is_empty());
        assert_eq!(
            c["chunk_id"],
            h(&format!("okf-chunk-v1\n{strategy}\n{unit}\n{n}\n{text}")).as_str()
        );
        let parent = by_id[c["parent_id"].as_str().unwrap()];
        assert_eq!(parent["unit_id"], c["unit_id"]);
        assert!(c["embed_text"].as_str().unwrap().ends_with(text));
        assert_eq!(c["source_status"], manifest["source_status"]);
        for cit in c["citations"].as_array().unwrap() {
            let (a, b) = (
                cit["start_byte"].as_u64().unwrap() as usize,
                cit["end_byte"].as_u64().unwrap() as usize,
            );
            assert!(a < b && b <= text.len());
            assert!(text.is_char_boundary(a) && text.is_char_boundary(b));
        }
    }
    for u in units {
        let id = u["unit_id"].as_str().unwrap();
        assert_eq!(
            u["chunk_count"].as_u64().unwrap(),
            chunks.iter().filter(|c| c["unit_id"] == id).count() as u64
        );
    }
    Delivery {
        manifest,
        parents,
        chunks,
    }
}

fn run(input: &Path, dir: &Path, caps: Caps) -> Delivery {
    let out = dir.join(format!("salida-{}-{}.zip", caps.parent_max, caps.child_max));
    okf_segmenter::segment(input, &out, &caps, LIMITS)
        .unwrap_or_else(|e| panic!("{}: {e}", input.display()));
    check(input, &out, caps)
}

#[test]
fn every_format_meets_the_contract_with_default_and_smaller_caps() {
    let tmp = tempfile::tempdir().unwrap();
    for (i, example) in [
        "pdf/muestras/informe_tecnico.pdf",
        "pdf/muestras/articulo_columnas.pdf",
        "docx/muestras/guia_tecnica.docx",
        "docx/muestras/informe_revisado.docx",
        "pptx/rich.pptx",
        "pptx/multiple.pptx",
        "xlsx/muestras/ventas_trimestrales.xlsx",
        "xlsx/muestras/libro_con_perdidas.xlsx",
    ]
    .into_iter()
    .enumerate()
    {
        let dir = tmp.path().join(i.to_string());
        fs::create_dir(&dir).unwrap();
        let input = bundle(&dir, example);
        let default = run(&input, &dir, Caps::default());
        let small = run(&input, &dir, Caps::new(1000, 128).unwrap());
        assert_ne!(default.manifest["result_id"], small.manifest["result_id"]);
        if let (Some(a), Some(b)) = (default.chunks.first(), small.chunks.first()) {
            assert_ne!(a["chunk_id"], b["chunk_id"], "{example}");
            assert_ne!(a["parent_id"], b["parent_id"], "{example}");
        }
        // Repetir da la misma entrega.
        let again = run(&input, &dir, Caps::default());
        assert_eq!(again.chunks, default.chunks, "{example}");
        assert_eq!(again.manifest, default.manifest, "{example}");
    }
}

#[test]
fn the_pdf_passage_of_the_specification() {
    let tmp = tempfile::tempdir().unwrap();
    let input = bundle(tmp.path(), "pdf/muestras/informe_tecnico.pdf");
    let d = run(&input, tmp.path(), Caps::default());
    let first = &d.chunks[0];
    let text = "Este informe describe la migración ficticia de un sistema de inventario a una nueva plataforma. Todos los nombres, cifras y fechas son artificiales y solo sirven para probar la conversión de documentos.";
    assert_eq!(first["text"], text);
    assert_eq!(
        first["embed_text"],
        format!("Informe técnico de migración\n\n{text}").as_str()
    );
    assert_eq!(
        first["headings"],
        serde_json::json!(["Informe técnico de migración"])
    );
    assert_eq!(first["channel"], "main");
    let citation = &first["citations"][0];
    assert_eq!(
        (
            citation["start_byte"].as_u64(),
            citation["end_byte"].as_u64()
        ),
        (Some(0), Some(204))
    );
    assert_eq!(citation["precision"], "span");
    assert_eq!(citation["span"]["id"], "u-2");
    assert_eq!(citation["span"]["boxes"][0]["page"], 1);
    // El JSON de la cita conserva los números tal como los escribió el productor.
    let raw = String::from_utf8(entry(
        &tmp.path().join("salida-2000-256.zip"),
        "chunks.jsonl",
    ))
    .unwrap();
    assert!(raw.lines().next().unwrap().contains(r#""x0":72.00"#));
    let parent = &d.parents[0];
    assert_eq!(parent["text"], text);
    assert_eq!(first["parent_id"], parent["parent_id"]);
}

#[test]
fn a_partial_source_keeps_its_status_and_an_empty_input_has_zero_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("parcial");
    fs::create_dir(&dir).unwrap();
    let input = bundle(&dir, "xlsx/muestras/libro_con_perdidas.xlsx");
    let d = run(&input, &dir, Caps::default());
    assert_eq!(d.manifest["source_status"], "partial");
    assert_eq!(d.manifest["segmentation_status"], "complete");
    assert!(!d.chunks.is_empty());
    assert!(d.chunks.iter().all(|c| c["source_status"] == "partial"));

    // Escaneo sin OCR: unidades en el manifiesto y dos JSONL vacíos.
    let dir = tmp.path().join("vacio");
    fs::create_dir(&dir).unwrap();
    let input = bundle(&dir, "pdf/muestras/escaneado_ocr.pdf");
    let d = run(&input, &dir, Caps::default());
    assert_eq!((d.parents.len(), d.chunks.len()), (0, 0));
    let units = d.manifest["units"].as_array().unwrap();
    assert!(!units.is_empty());
    assert!(units.iter().all(|u| u["notices"][0]["code"] == "no_text"));
    let out = dir.join("salida-2000-256.zip");
    assert!(entry(&out, "chunks.jsonl").is_empty() && entry(&out, "parents.jsonl").is_empty());
}

#[test]
fn a_refused_input_leaves_no_delivery() {
    let tmp = tempfile::tempdir().unwrap();
    let garbage = tmp.path().join("garbage.zip");
    fs::write(&garbage, b"no es un zip").unwrap();
    let out = tmp.path().join("salida.zip");
    let err = okf_segmenter::segment(&garbage, &out, &Caps::default(), LIMITS).unwrap_err();
    assert!(matches!(err, okf_segmenter::Failure::Refused(_)));
    assert!(!out.exists());
}

/// Corpus publicado por la API (`tools/seg_corpus.sh`); se omite sin `OKF_SEG_CORPUS`.
#[test]
fn the_published_corpus_is_segmented() {
    let Some(dir) = std::env::var_os("OKF_SEG_CORPUS") else {
        eprintln!("prueba omitida: OKF_SEG_CORPUS no indica el corpus de tools/seg_corpus.sh");
        return;
    };
    let dir = Path::new(&dir);
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    for b in manifest["bundles"].as_array().unwrap() {
        let input = dir.join(b["bundle"].as_str().unwrap());
        let d = run(&input, tmp.path(), Caps::default());
        assert_eq!(d.manifest["source_status"], b["status"]);
        let ocr = |c: &Value| c["flags"].as_array().unwrap().iter().any(|f| f == "ocr");
        // El corpus se convierte con el OCR activo: el escaneo se transcribe y cada
        // fragmento lleva la señal; en las capturas, el fragmento que contiene el texto
        // de las imágenes.
        match b["bundle"].as_str().unwrap() {
            "pdf/muestras/escaneado_ocr.pdf.zip" => {
                assert!(!d.chunks.is_empty() && d.chunks.iter().all(ocr));
            }
            "pdf/muestras/imagenes_con_texto.pdf.zip" => {
                assert!(d.chunks.iter().any(ocr));
            }
            "pdf/muestras/informe_tecnico.pdf.zip" => assert!(!d.chunks.iter().any(ocr)),
            _ => {}
        }
    }
}
