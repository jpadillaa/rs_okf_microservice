//! Escritor único de la entrega: `manifest.json`, `parents.jsonl`, `chunks.jsonl` y
//! `conversion-report.md` (especificación del segmentador, §2 y §3).
use crate::config::{self, CONTRACT_VERSION, Caps, STRATEGY};
use crate::engine::{self, Citation, Fragment, Parent};
use crate::inventory::Input;
use crate::reader::Notice;
use anyhow::Result;
use serde::Serialize;
use serde_json::value::RawValue;
use std::{fs, io::Write, path::Path};
use zip::{CompressionMethod, DateTime, ZipWriter, write::SimpleFileOptions};

/// Nombres de la entrega, en el orden en que se escriben.
pub const FILES: [&str; 4] = [
    "manifest.json",
    "parents.jsonl",
    "chunks.jsonl",
    "conversion-report.md",
];

/// Resultado de una unidad.
#[derive(Debug, Default)]
pub struct UnitResult {
    pub parents: Vec<Parent>,
    pub notices: Vec<Notice>,
}

/// Datos de la entrega que se devuelven al llamador.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub result_id: String,
    pub bundle_sha256: String,
    pub strategy_sha256: String,
    pub segmentation_status: &'static str,
    pub parent_count: usize,
    pub chunk_count: usize,
    /// Formato del original (`pdf`, `docx`, `pptx`, `xlsx`).
    pub format: String,
    /// Unidades del inventario.
    pub unit_count: usize,
    /// Avisos por código, en orden alfabético: causas de omisión para las métricas.
    pub notices: std::collections::BTreeMap<&'static str, usize>,
}

#[derive(Serialize)]
struct CitationOut<'a> {
    start_byte: usize,
    end_byte: usize,
    precision: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cell_range: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cell_record: Option<Box<RawValue>>,
    span: Box<RawValue>,
}

#[derive(Serialize)]
struct ChunkOut<'a> {
    chunk_id: String,
    parent_id: &'a str,
    unit_id: &'a str,
    ordinal: usize,
    text: &'a str,
    embed_text: String,
    channel: &'static str,
    headings: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    columns: Option<&'a [String]>,
    flags: &'a [&'static str],
    #[serde(skip_serializing_if = "Option::is_none")]
    document_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<&'a str>,
    source_status: &'a str,
    citations: Vec<CitationOut<'a>>,
}

#[derive(Serialize)]
struct ParentOut<'a> {
    parent_id: &'a str,
    unit_id: &'a str,
    ordinal: usize,
    text: &'a str,
    channel: &'static str,
    headings: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    columns: Option<&'a [String]>,
    flags: &'a [&'static str],
    #[serde(skip_serializing_if = "Option::is_none")]
    document_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<&'a str>,
    source_status: &'a str,
    citations: Vec<CitationOut<'a>>,
}

#[derive(Serialize)]
struct Params {
    parent_max_tokens: usize,
    child_max_tokens: usize,
}

#[derive(Serialize)]
struct SourceFile<'a> {
    path: &'a str,
    sha256: &'a str,
}

#[derive(Serialize)]
struct NoticeOut<'a> {
    code: &'static str,
    detail: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    span_id: Option<&'a str>,
}

#[derive(Serialize)]
struct UnitOut<'a> {
    unit_id: &'a str,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<&'a str>,
    parent_count: usize,
    chunk_count: usize,
    notices: Vec<NoticeOut<'a>>,
}

#[derive(Serialize)]
struct Manifest<'a> {
    contract_version: &'static str,
    strategy: &'static str,
    strategy_params: Params,
    strategy_sha256: &'a str,
    bundle_sha256: &'a str,
    result_id: &'a str,
    format: &'a str,
    profile_version: &'a str,
    converter_version: &'a str,
    converter_commit: &'a str,
    conversion_id: &'a str,
    settings_sha256: &'a str,
    source_file: SourceFile<'a>,
    document_title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    document_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<&'a str>,
    source_status: &'a str,
    reproducible: bool,
    segmentation_status: &'static str,
    parent_count: usize,
    chunk_count: usize,
    units: Vec<UnitOut<'a>>,
}

fn citations(list: &[Citation]) -> Result<Vec<CitationOut<'_>>> {
    list.iter()
        .map(|c| {
            Ok(CitationOut {
                start_byte: c.start,
                end_byte: c.end,
                precision: c.cite.precision.as_str(),
                cell_range: c.cite.cell_range.as_deref(),
                cell_record: c
                    .cite
                    .cell_record
                    .as_deref()
                    .map(|r| RawValue::from_string(r.to_owned()))
                    .transpose()?,
                span: RawValue::from_string(c.cite.span.json.clone())?,
            })
        })
        .collect()
}

fn columns(f: &Fragment) -> Option<&[String]> {
    f.columns.as_deref()
}

/// Escribe la entrega en `out` y devuelve su resumen.
#[allow(clippy::too_many_arguments)]
pub fn write(
    out: &Path,
    input: &Input,
    results: &[UnitResult],
    caps: &Caps,
    bundle_sha256: &str,
    format: &str,
    source_status: &str,
) -> Result<Summary> {
    let doc = &input.document;
    let strategy_sha256 = caps.strategy_sha256();
    let result_id = config::result_id(&strategy_sha256, bundle_sha256);
    let key = doc.document_key.as_deref();
    let access = doc.access.as_deref();
    let mut parents_jsonl = Vec::new();
    let mut chunks_jsonl = Vec::new();
    let mut units = Vec::new();
    let (mut parent_count, mut chunk_count) = (0, 0);
    for (unit, result) in input.units.iter().zip(results) {
        let mut ordinal = 0;
        let mut unit_chunks = 0;
        for (p, parent) in result.parents.iter().enumerate() {
            let parent_id = config::parent_id(&strategy_sha256, &unit.unit_id, p + 1);
            let f = &parent.fragment;
            serde_json::to_writer(
                &mut parents_jsonl,
                &ParentOut {
                    parent_id: &parent_id,
                    unit_id: &unit.unit_id,
                    ordinal: p + 1,
                    text: &f.text,
                    channel: f.channel.as_str(),
                    headings: &f.headings,
                    columns: columns(f),
                    flags: &f.flags,
                    document_key: key,
                    access,
                    source_status,
                    citations: citations(&f.citations)?,
                },
            )?;
            parents_jsonl.push(b'\n');
            for child in &parent.children {
                ordinal += 1;
                serde_json::to_writer(
                    &mut chunks_jsonl,
                    &ChunkOut {
                        chunk_id: config::chunk_id(
                            &strategy_sha256,
                            &unit.unit_id,
                            ordinal,
                            &child.text,
                        ),
                        parent_id: &parent_id,
                        unit_id: &unit.unit_id,
                        ordinal,
                        text: &child.text,
                        embed_text: engine::embed_text(&doc.title, child, caps),
                        channel: child.channel.as_str(),
                        headings: &child.headings,
                        columns: columns(child),
                        flags: &child.flags,
                        document_key: key,
                        access,
                        source_status,
                        citations: citations(&child.citations)?,
                    },
                )?;
                chunks_jsonl.push(b'\n');
            }
            unit_chunks = ordinal;
        }
        parent_count += result.parents.len();
        chunk_count += unit_chunks;
        units.push(UnitOut {
            unit_id: &unit.unit_id,
            title: &unit.title,
            parent: unit.parent.as_deref(),
            previous: unit.previous.as_deref(),
            next: unit.next.as_deref(),
            parent_count: result.parents.len(),
            chunk_count: unit_chunks,
            notices: result
                .notices
                .iter()
                .map(|n| NoticeOut {
                    code: n.code,
                    detail: &n.detail,
                    span_id: n.span_id.as_deref(),
                })
                .collect(),
        });
    }
    let segmentation_status = if results
        .iter()
        .any(|r| r.notices.iter().any(|n| n.code == "uncitable_text"))
    {
        "partial"
    } else {
        "complete"
    };
    let manifest = Manifest {
        contract_version: CONTRACT_VERSION,
        strategy: STRATEGY,
        strategy_params: Params {
            parent_max_tokens: caps.parent_max,
            child_max_tokens: caps.child_max,
        },
        strategy_sha256: &strategy_sha256,
        bundle_sha256,
        result_id: &result_id,
        format,
        profile_version: &doc.profile_version,
        converter_version: &doc.converter_version,
        converter_commit: &doc.converter_commit,
        conversion_id: &doc.conversion_id,
        settings_sha256: &doc.settings_sha256,
        source_file: SourceFile {
            path: &doc.source_path,
            sha256: &doc.source_sha256,
        },
        document_title: &doc.title,
        document_key: key,
        access,
        source_status,
        reproducible: doc.reproducible,
        segmentation_status,
        parent_count,
        chunk_count,
        units,
    };
    let mut manifest_json = serde_json::to_vec_pretty(&manifest)?;
    manifest_json.push(b'\n');

    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(DateTime::default())
        .unix_permissions(0o644);
    let mut zip = ZipWriter::new(fs::File::create(out)?);
    for (name, bytes) in
        FILES
            .iter()
            .zip([&manifest_json, &parents_jsonl, &chunks_jsonl, &input.report])
    {
        zip.start_file(*name, options)?;
        zip.write_all(bytes)?;
    }
    zip.finish()?.sync_all()?;
    Ok(Summary {
        result_id,
        bundle_sha256: bundle_sha256.to_owned(),
        strategy_sha256,
        segmentation_status,
        parent_count,
        chunk_count,
        format: format.to_owned(),
        unit_count: results.len(),
        notices: results
            .iter()
            .flat_map(|r| &r.notices)
            .fold(Default::default(), |mut m, n| {
                *m.entry(n.code).or_default() += 1;
                m
            }),
    })
}
