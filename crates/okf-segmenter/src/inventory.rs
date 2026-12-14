//! Inventario ordenado de unidades de un bundle admitido (especificación del
//! segmentador, §4, paso 1).
//!
//! Sigue el índice de `contenido/`; un concepto enlazado varias veces tiene una sola
//! entrada, y los que el índice no enlaza van al final por su ruta. El orden físico del
//! ZIP es irrelevante.
use crate::block::Span;
use anyhow::{Context, Result};
use okf_bundle::markdown::{self, frontmatter, link_targets, local_target};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{collections::HashMap, fs, io::Read, path::Path, sync::Arc};
use yaml_serde::Value as Yaml;
use zip::ZipArchive;

/// Metadatos de `documento.md`.
#[derive(Debug, Default)]
pub struct Document {
    pub title: String,
    pub profile_version: String,
    pub converter_version: String,
    pub converter_commit: String,
    pub conversion_id: String,
    pub settings_sha256: String,
    pub source_path: String,
    pub source_sha256: String,
    pub document_key: Option<String>,
    pub access: Option<String>,
    pub reproducible: bool,
}

/// Concepto de `contenido/`.
#[derive(Debug, Default)]
pub struct Unit {
    pub path: String,
    pub unit_id: String,
    pub title: String,
    pub parent: Option<String>,
    pub previous: Option<String>,
    pub next: Option<String>,
    /// Señales del concepto, que se aplican a todo su contenido.
    pub flags: Vec<&'static str>,
    /// Cuerpo Markdown, sin frontmatter.
    pub body: String,
    /// Localizadores del frontmatter y del archivo `block_spans`, por identificador.
    pub spans: HashMap<String, Arc<Span>>,
    /// Primer localizador del frontmatter: el del concepto completo.
    pub unit_span: Option<Arc<Span>>,
    /// Motivo de exclusión de la selección editorial, si lo hay.
    pub excluded: Option<String>,
    /// Tipo del concepto (`type`).
    pub kind: String,
    /// Región grande de XLSX: su CSV completo y sus registros por celda, si el bundle
    /// los incluye.
    pub region: Option<RegionData>,
}

/// Datos completos de una región `Sheet Region`.
#[derive(Debug, Default)]
pub struct RegionData {
    pub csv: Option<String>,
    pub cells: Option<String>,
}

/// Recurso de `assets/` enlazado desde el cuerpo con el sufijo `suffix`.
fn asset(path: &str, body: &str, suffix: &str, names: &[String]) -> Option<String> {
    link_targets(body)
        .into_iter()
        .filter_map(|t| local_target(path, t))
        .find(|p| p.starts_with("assets/") && p.ends_with(suffix))
        .filter(|p| names.contains(p))
}

/// Bundle leído.
#[derive(Debug, Default)]
pub struct Input {
    pub document: Document,
    /// Bytes exactos de `conversion-report.md`.
    pub report: Vec<u8>,
    pub units: Vec<Unit>,
}

fn text(v: &Yaml, key: &str) -> String {
    v.get(key)
        .and_then(Yaml::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn opt(v: &Yaml, key: &str) -> Option<String> {
    v.get(key).and_then(Yaml::as_str).map(str::to_owned)
}

fn yes(v: &Yaml, key: &str) -> bool {
    v.get(key).and_then(Yaml::as_bool).unwrap_or(false)
}

/// Lee el bundle de `path`, ya admitido.
pub fn read(path: &Path) -> Result<Input> {
    let mut z = ZipArchive::new(fs::File::open(path)?)?;
    let doc_md = markdown::read_text(&mut z, markdown::DOCUMENT)?;
    let d = frontmatter(&doc_md)?;
    let source = d.get("source_file").cloned().unwrap_or_default();
    let document = Document {
        title: text(&d, "title"),
        profile_version: text(&d, "profile_version"),
        converter_version: text(&d, "converter_version"),
        converter_commit: text(&d, "converter_commit"),
        conversion_id: text(&d, "conversion_id"),
        settings_sha256: text(&d, "settings_sha256"),
        source_path: text(&source, "path"),
        source_sha256: text(&source, "sha256"),
        document_key: opt(&d, "document_key"),
        access: opt(&d, "access"),
        reproducible: d.get("reproducible").and_then(Yaml::as_bool) != Some(false),
    };
    let mut report = Vec::new();
    z.by_name("conversion-report.md")?
        .read_to_end(&mut report)?;

    let names: Vec<String> = (0..z.len())
        .filter_map(|i| {
            z.name_for_index(i)
                .and_then(Result::ok)
                .map(|n| n.into_owned())
        })
        .collect();
    let index = "contenido/index.md";
    let mut order: Vec<String> = Vec::new();
    if names.iter().any(|n| n == index) {
        let md = markdown::read_text(&mut z, index)?;
        for target in link_targets(&md) {
            if let Some(p) = local_target(index, target)
                && p.starts_with("contenido/")
                && p.ends_with(".md")
                && names.contains(&p)
                && !order.contains(&p)
            {
                order.push(p);
            }
        }
    }
    let mut rest: Vec<String> = names
        .iter()
        .filter(|n| {
            n.starts_with("contenido/")
                && n.ends_with(".md")
                && n.as_str() != index
                && !n["contenido/".len()..].contains('/')
                && !order.contains(n)
        })
        .cloned()
        .collect();
    rest.sort();
    order.extend(rest);

    let mut units = Vec::new();
    for path in order {
        let md = markdown::read_text(&mut z, &path)?;
        let fm = frontmatter(&md).with_context(|| format!("{path}: frontmatter ilegible"))?;
        let body = md[4..]
            .find("\n---\n")
            .map(|e| md[4 + e + 5..].to_owned())
            .unwrap_or_default();
        let mut spans = HashMap::new();
        let mut unit_span = None;
        if let Some(list) = fm.get("source_spans").and_then(Yaml::as_sequence) {
            for s in list {
                let json = serde_json::to_string(s)?;
                let span = Arc::new(span(&json)?);
                unit_span.get_or_insert_with(|| span.clone());
                spans.insert(span.id.clone(), span);
            }
        }
        if let Some(file) = fm.get("block_spans").and_then(Yaml::as_str) {
            let name = file.trim_start_matches('/');
            let raw = markdown::read_text(&mut z, name)?;
            #[derive(Deserialize)]
            struct File<'a> {
                #[serde(borrow)]
                source_spans: Vec<&'a RawValue>,
            }
            let f: File =
                serde_json::from_str(&raw).with_context(|| format!("{name}: ilegible"))?;
            for s in f.source_spans {
                let span = Arc::new(span(&minify(s.get()))?);
                spans.insert(span.id.clone(), span);
            }
        }
        let mut flags = Vec::new();
        if text(&fm, "status") == "draft" {
            flags.push("draft");
        }
        for f in ["title_inferred", "visual_only", "view_hides_text"] {
            if yes(&fm, f) {
                flags.push(f);
            }
        }
        let excluded = opt(&fm, "sheet_state")
            .map(|s| format!("La hoja del concepto está oculta en el libro ({s})."));
        let kind = text(&fm, "type");
        let region = if kind == "Sheet Region" {
            let mut read = |suffix| -> Result<Option<String>> {
                asset(&path, &body, suffix, &names)
                    .map(|name| markdown::read_text(&mut z, &name))
                    .transpose()
            };
            Some(RegionData {
                csv: read(".csv")?,
                cells: read("-celdas.jsonl")?,
            })
        } else {
            None
        };
        units.push(Unit {
            unit_id: text(&fm, "unit_id"),
            title: text(&fm, "title"),
            parent: opt(&fm, "parent"),
            previous: opt(&fm, "previous"),
            next: opt(&fm, "next"),
            flags,
            body,
            spans,
            unit_span,
            excluded,
            kind,
            region,
            path,
        });
    }
    // Una región hereda la visibilidad de su hoja.
    let hidden: HashMap<String, String> = units
        .iter()
        .filter_map(|u| Some((u.path.clone(), u.excluded.clone()?)))
        .collect();
    for u in &mut units {
        if u.excluded.is_none()
            && let Some(reason) = u.parent.as_ref().and_then(|p| hidden.get(p))
        {
            u.excluded = Some(reason.clone());
        }
    }
    Ok(Input {
        document,
        report,
        units,
    })
}

/// Localizador a partir de su JSON compacto.
fn span(json: &str) -> Result<Span> {
    #[derive(Deserialize)]
    struct Head {
        id: String,
        kind: String,
        from: Option<u64>,
        to: Option<u64>,
    }
    let h: Head = serde_json::from_str(json).context("localizador ilegible")?;
    Ok(Span {
        pages: match (h.kind.as_str(), h.from, h.to) {
            ("pdf_pages", Some(from), Some(to)) => Some((from, to)),
            _ => None,
        },
        id: h.id,
        json: json.to_owned(),
    })
}

/// JSON sin espacios fuera de las cadenas, con los números tal como se escribieron.
fn minify(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let (mut in_string, mut escaped) = (false, false);
    for c in json.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if !c.is_whitespace() {
            in_string = c == '"';
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minify_keeps_strings_and_numbers() {
        assert_eq!(
            minify(r#"{"id": "u 2", "boxes": [{"x0": 72.00, "t": "a\" b"}]}"#),
            r#"{"id":"u 2","boxes":[{"x0":72.00,"t":"a\" b"}]}"#
        );
    }
}
