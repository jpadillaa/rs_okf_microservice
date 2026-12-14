//! Identidad de las entregas (plan 5, SEG7): el resultado depende de los bytes del ZIP y
//! los fragmentos, de su unidad, ordinal y texto.
use okf_bundle::Limits;
use okf_segmenter::config::Caps;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::Path,
};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const LIMITS: Limits = Limits {
    entries: 4096,
    entry_bytes: 128 << 20,
    total_bytes: 512 << 20,
};

/// Copia el ZIP en orden inverso, sin compresión y con `edit` aplicado a sus textos.
fn repack(src: &Path, dst: &Path, edit: impl Fn(&str, String) -> String) {
    let mut z = ZipArchive::new(fs::File::open(src).unwrap()).unwrap();
    let mut w = ZipWriter::new(fs::File::create(dst).unwrap());
    for i in (0..z.len()).rev() {
        let mut e = z.by_index(i).unwrap();
        let name = e.name().unwrap().into_owned();
        let mut bytes = Vec::new();
        e.read_to_end(&mut bytes).unwrap();
        if name.ends_with(".md") {
            bytes = edit(&name, String::from_utf8(bytes).unwrap()).into_bytes();
        }
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        w.start_file(name, options).unwrap();
        w.write_all(&bytes).unwrap();
    }
    w.finish().unwrap();
}

struct Result {
    manifest: Value,
    /// `chunk_id` por (unidad, ordinal, texto).
    chunks: BTreeMap<(String, u64, String), String>,
}

fn run(input: &Path, dir: &Path, name: &str) -> Result {
    let out = dir.join(name);
    okf_segmenter::segment(input, &out, &Caps::default(), LIMITS)
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut z = ZipArchive::new(fs::File::open(&out).unwrap()).unwrap();
    let mut read = |n: &str| {
        let mut s = String::new();
        z.by_name(n).unwrap().read_to_string(&mut s).unwrap();
        s
    };
    let manifest = serde_json::from_str(&read("manifest.json")).unwrap();
    let chunks = read("chunks.jsonl")
        .lines()
        .map(|l| {
            let c: Value = serde_json::from_str(l).unwrap();
            (
                (
                    c["unit_id"].as_str().unwrap().to_owned(),
                    c["ordinal"].as_u64().unwrap(),
                    c["text"].as_str().unwrap().to_owned(),
                ),
                c["chunk_id"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    Result { manifest, chunks }
}

#[test]
fn repacked_content_changes_the_result_but_keeps_chunk_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let input = okf_microservice::convert_for_tests(
        Path::new("../../examples/docx/muestras/guia_tecnica.docx"),
        tmp.path(),
    )
    .unwrap();
    let repacked = tmp.path().join("reempaquetado.zip");
    repack(&input, &repacked, |_, t| t);
    assert_ne!(fs::read(&input).unwrap(), fs::read(&repacked).unwrap());
    let a = run(&input, tmp.path(), "a.zip");
    let b = run(&repacked, tmp.path(), "b.zip");
    assert_ne!(a.manifest["bundle_sha256"], b.manifest["bundle_sha256"]);
    assert_ne!(a.manifest["result_id"], b.manifest["result_id"]);
    assert_eq!(a.manifest["conversion_id"], b.manifest["conversion_id"]);
    assert!(!a.chunks.is_empty());
    assert_eq!(a.chunks, b.chunks);
}

#[test]
fn unreproducible_bundles_with_one_conversion_id_differ_by_result_id() {
    let tmp = tempfile::tempdir().unwrap();
    let input = okf_microservice::convert_for_tests(
        Path::new("../../examples/pdf/muestras/informe_tecnico.pdf"),
        tmp.path(),
    )
    .unwrap();
    let unreproducible = |name: &str, t: String| {
        if name == "documento.md" || name == "conversion-report.md" {
            t.replacen("---\n", "---\nreproducible: false\n", 1)
        } else {
            t
        }
    };
    let first = tmp.path().join("primera.zip");
    let second = tmp.path().join("segunda.zip");
    repack(&input, &first, unreproducible);
    // Otra ejecución con OCR: el mismo concepto con un texto reconocido distinto.
    repack(&input, &second, |name, t| {
        let t = unreproducible(name, t);
        if name.starts_with("contenido/") && name != "contenido/index.md" {
            t.replace("migración ficticia", "migración fictlcia")
        } else {
            t
        }
    });
    let a = run(&first, tmp.path(), "a.zip");
    let b = run(&second, tmp.path(), "b.zip");
    assert_eq!(a.manifest["conversion_id"], b.manifest["conversion_id"]);
    assert_eq!(a.manifest["reproducible"], false);
    assert_ne!(a.manifest["result_id"], b.manifest["result_id"]);
    assert_ne!(a.chunks, b.chunks);
}
