//! `POST /v1/segmentations` con el ejecutable real como proceso hijo (plan 5, SEG3).
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use okf_bundle::Limits;
use okf_segmenter::{config::Caps, server::Settings};
use serde_json::Value;
use std::{
    fs,
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tower::ServiceExt;
use zip::ZipArchive;

fn settings(work: &Path) -> Settings {
    Settings {
        addr: "127.0.0.1:0".into(),
        work_dir: work.to_path_buf(),
        caps: Caps::default(),
        limits: Limits {
            entries: 20_000,
            entry_bytes: 512 << 20,
            total_bytes: 2048 << 20,
        },
        max_upload: 512 << 20,
        slots: 1,
        timeout: Duration::from_secs(120),
        upload_timeout: Duration::from_secs(60),
        download_timeout: Duration::from_secs(60),
        shutdown_grace: Duration::from_secs(5),
        child: okf_segmenter::isolation::ChildLimits {
            memory_mb: 2048,
            cpu_s: 120,
            output_mb: 1024,
        },
        exe: PathBuf::from(env!("CARGO_BIN_EXE_okf-segmenter")),
    }
}

fn bundle(dir: &Path, example: &str) -> Vec<u8> {
    let path = okf_microservice::convert_for_tests(&Path::new("../../examples").join(example), dir)
        .unwrap();
    fs::read(path).unwrap()
}

async fn post(app: Router, content_type: &str, body: Vec<u8>) -> (StatusCode, String, Vec<u8>) {
    let response = app
        .oneshot(
            Request::post("/v1/segmentations")
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let ct = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, ct, bytes.to_vec())
}

fn code(body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap();
    assert!(v["message"].is_string());
    v["code"].as_str().unwrap().to_owned()
}

fn entry(zip: &[u8], name: &str) -> String {
    let mut z = ZipArchive::new(Cursor::new(zip)).unwrap();
    let mut s = String::new();
    z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
    s
}

/// Copia el ZIP cambiando el texto de las entradas que indica `edit`.
fn rewrite(src: &[u8], edit: impl Fn(&str, String) -> String) -> Vec<u8> {
    let mut original = ZipArchive::new(Cursor::new(src)).unwrap();
    let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for i in 0..original.len() {
        let mut e = original.by_index(i).unwrap();
        let name = e.name().unwrap().into_owned();
        let mut bytes = Vec::new();
        e.read_to_end(&mut bytes).unwrap();
        if name.ends_with(".md") || name.ends_with(".json") {
            bytes = edit(&name, String::from_utf8(bytes).unwrap()).into_bytes();
        }
        out.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        out.write_all(&bytes).unwrap();
    }
    out.finish().unwrap().into_inner()
}

#[tokio::test]
async fn the_pdf_passage_through_the_api() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let input = bundle(tmp.path(), "pdf/muestras/informe_tecnico.pdf");
    let app = okf_segmenter::server::router(settings(&work)).unwrap();
    let (status, ct, zip) = post(app, "application/zip", input).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&zip));
    assert_eq!(ct, "application/zip");
    // El registro completo del ejemplo de la especificación, §2.
    let line = entry(&zip, "chunks.jsonl")
        .lines()
        .next()
        .unwrap()
        .to_owned();
    let text = "Este informe describe la migración ficticia de un sistema de inventario a una nueva plataforma. Todos los nombres, cifras y fechas son artificiales y solo sirven para probar la conversión de documentos.";
    let expected = serde_json::json!({
        "chunk_id": "e5d5cc4d0cba367eb2dc143be30515a07828b0454d180c8ee4b3aef85bed7ccb",
        "parent_id": "2225cdf771bad47428f318b58397fddc3cc1ed4e746a0d24a3be5927cae72a81",
        "unit_id": "90391b29e50ccedf705564393c6798c9a8a70c5834e015614f527553fea4ffb7/contenido/seccion-001.md",
        "ordinal": 1,
        "text": text,
        "embed_text": format!("Informe técnico de migración\n\n{text}"),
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
    });
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), expected);
    assert!(
        line.contains(
            r#""boxes":[{"page":1,"x0":72.00,"top":104.53,"x1":512.54,"bottom":142.03}]"#
        )
    );
    let manifest: Value = serde_json::from_str(&entry(&zip, "manifest.json")).unwrap();
    assert_eq!(manifest["segmentation_status"], "complete");
    // El área temporal de la petición se libera al terminar la descarga.
    assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
}

#[tokio::test]
async fn errors_have_their_status_and_code() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let good = bundle(tmp.path(), "pdf/muestras/breve.pdf");
    let app = || okf_segmenter::server::router(settings(&work)).unwrap();

    let (s, _, b) = post(app(), "application/json", good.clone()).await;
    assert_eq!(
        (s, code(&b).as_str()),
        (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type")
    );
    let (s, _, b) = post(app(), "application/zip", Vec::new()).await;
    assert_eq!(
        (s, code(&b).as_str()),
        (StatusCode::BAD_REQUEST, "invalid_archive")
    );
    let (s, _, b) = post(app(), "application/zip", b"no es un zip".to_vec()).await;
    assert_eq!(
        (s, code(&b).as_str()),
        (StatusCode::BAD_REQUEST, "invalid_archive")
    );

    let profile = rewrite(&good, |n, t| {
        if n == "documento.md" || n == "conversion-report.md" {
            t.replace("profile_version: \"1.28.0\"", "profile_version: \"1.23.0\"")
        } else {
            t
        }
    });
    let (s, _, b) = post(app(), "application/zip", profile).await;
    assert_eq!(
        (s, code(&b).as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "unsupported_profile")
    );

    let marker = rewrite(&good, |n, t| {
        if n.starts_with("contenido/") && n.ends_with(".md") && n != "contenido/index.md" {
            t.replacen("<!-- okf-source-span: u-", "<!-- okf-source-span: x-", 1)
        } else {
            t
        }
    });
    let (s, _, b) = post(app(), "application/zip", marker).await;
    assert_eq!(
        (s, code(&b).as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_bundle")
    );

    let mut small = settings(&work);
    small.max_upload = 1024;
    let (s, _, b) = post(
        okf_segmenter::server::router(small).unwrap(),
        "application/zip",
        good.clone(),
    )
    .await;
    assert_eq!(
        (s, code(&b).as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, "limit_exceeded")
    );

    let mut busy = settings(&work);
    busy.slots = 0;
    let (s, _, b) = post(
        okf_segmenter::server::router(busy).unwrap(),
        "application/zip",
        good,
    )
    .await;
    assert_eq!(
        (s, code(&b).as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable")
    );
    // Ningún rechazo deja archivos de la petición.
    assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
}
