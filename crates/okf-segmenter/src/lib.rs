//! Segmentador para RAG de bundles OKF (plan 5). Contiene la admisión del bundle de
//! entrada (SEG1) y el motor común, el escritor y el verificador de la entrega (SEG2).
//! El servicio HTTP llega en SEG3. [Especificación](../../../docs/especificacion/SEGMENTACION_PARA_RAG.md)
pub mod admission;
pub mod block;
pub mod config;
pub mod engine;
pub mod inventory;
pub mod isolation;
pub mod output;
pub mod reader;
pub mod server;
pub mod verify;
pub mod xlsx;

use admission::{Code, Refusal};
use okf_bundle::Limits;
use output::{Summary, UnitResult};
use reader::Notice;
use std::{fmt, fs, path::Path};

/// Fallo de una segmentación: un rechazo de la entrada con su código de la API, o un
/// fallo interno que no autoriza la entrega.
#[derive(Debug)]
pub enum Failure {
    Refused(Refusal),
    Internal(anyhow::Error),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Refused(r) => r.fmt(f),
            Failure::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for Failure {}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Failure::Internal(e)
    }
}

/// Segmenta el bundle de `input` y escribe la entrega verificada en `output`. Si algo
/// falla, `output` no queda escrito.
pub fn segment(
    input: &Path,
    output: &Path,
    caps: &config::Caps,
    limits: Limits,
) -> Result<Summary, Failure> {
    let admitted = admission::admit(input, limits).map_err(Failure::Refused)?;
    let bundle_sha256 = config::sha256(&fs::read(input).map_err(anyhow::Error::from)?);
    let bundle = inventory::read(input)?;
    let results = bundle
        .units
        .iter()
        .map(|unit| {
            unit_result(unit, caps, admitted.format).map_err(|e| {
                Failure::Refused(Refusal {
                    code: Code::InvalidBundle,
                    message: format!("{}: {e:#}", unit.path),
                })
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let write = || -> anyhow::Result<Summary> {
        let summary = output::write(
            output,
            &bundle,
            &results,
            caps,
            &bundle_sha256,
            admitted.format.extension(),
            &admitted.status,
        )?;
        verify::verify(output, &bundle, caps, &bundle_sha256)?;
        Ok(summary)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(output);
        Failure::Internal(e.context("la entrega no superó la verificación"))
    })
}

/// Padres, hijos y avisos de una unidad.
pub fn unit_result(
    unit: &inventory::Unit,
    caps: &config::Caps,
    format: okf_bundle::Format,
) -> anyhow::Result<UnitResult> {
    let mut result = UnitResult::default();
    if let Some(detail) = &unit.excluded {
        result.notices.push(Notice {
            code: "excluded_by_policy",
            detail: detail.clone(),
            span_id: None,
        });
        return Ok(result);
    }
    if let Some(region) = &unit.region {
        let span = unit
            .unit_span
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("la región no declara su localizador"))?;
        let csv = region
            .csv
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("falta el CSV de datos completos de la región"))?;
        let headers = reader::table_after(&unit.body, "Esquema")
            .unwrap_or_default()
            .into_iter()
            .skip(1)
            .filter_map(|r| Some((r.first()?.clone(), r.get(1)?.clone())))
            .collect();
        let blocks = xlsx::region_rows(&xlsx::Region {
            span,
            header_row: header_row(&unit.body),
            headers,
            csv,
            cells: region.cells.as_deref(),
        })?;
        result.parents = engine::segment(
            blocks
                .into_iter()
                .enumerate()
                .map(|(i, mut b)| {
                    b.origin = i;
                    b.flags = unit.flags.clone();
                    b
                })
                .collect(),
            &unit.title,
            caps,
        );
        if result.parents.is_empty() {
            result.notices.push(Notice {
                code: "no_text",
                detail: "La región no tiene filas de datos con contenido.".into(),
                span_id: None,
            });
        }
        return Ok(result);
    }
    let read = reader::read(
        &unit.body,
        &unit.title,
        &unit.spans,
        unit.unit_span.as_ref(),
        &unit.flags,
        format,
    )?;
    if read.hidden {
        result.notices.push(Notice {
            code: "excluded_by_policy",
            detail: "Diapositiva oculta en la presentación original.".into(),
            span_id: None,
        });
        return Ok(result);
    }
    for section in &read.excluded {
        result.notices.push(Notice {
            code: "excluded_by_policy",
            detail: format!("Sección «{section}» del conversor: fuera del texto buscable."),
            span_id: None,
        });
    }
    if read.coarse > 0 {
        result.notices.push(Notice {
            code: "coarse_citation",
            detail: format!(
                "{} bloque(s) sin marcador propio se citan con el localizador del concepto.",
                read.coarse
            ),
            span_id: unit.unit_span.as_ref().map(|s| s.id.clone()),
        });
    }
    if read.uncitable > 0 {
        result.notices.push(Notice {
            code: "uncitable_text",
            detail: format!(
                "{} bloque(s) de texto elegible sin localizador aplicable quedan fuera.",
                read.uncitable
            ),
            span_id: None,
        });
    }
    result.parents = engine::segment(read.blocks, &unit.title, caps);
    if result.parents.is_empty() && read.uncitable == 0 {
        result.notices.push(Notice {
            code: "no_text",
            detail: "El concepto no tiene texto elegible.".into(),
            span_id: None,
        });
    }
    Ok(result)
}

/// Fila de encabezado que declara el concepto de una región: «encabezado en la fila N»
/// (tabla de Excel) o «Encabezado detectado en la fila N».
fn header_row(body: &str) -> Option<u32> {
    let at = body
        .find("ncabezado en la fila ")
        .or_else(|| body.find("ncabezado detectado en la fila "))?;
    let rest = &body[at..];
    let rest = &rest[rest.find("fila ")? + 5..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use block::Span;
    use std::{collections::HashMap, sync::Arc};

    fn unit(body: &str, spans: &[&str], unit_span: bool) -> inventory::Unit {
        let spans: HashMap<String, Arc<Span>> = spans
            .iter()
            .map(|id| {
                (
                    id.to_string(),
                    Arc::new(Span {
                        id: id.to_string(),
                        json: format!(r#"{{"id":"{id}"}}"#),
                        pages: None,
                    }),
                )
            })
            .collect();
        inventory::Unit {
            path: "contenido/x.md".into(),
            unit_id: "u/contenido/x.md".into(),
            title: "X".into(),
            unit_span: unit_span.then(|| spans["seccion"].clone()),
            spans,
            body: body.into(),
            ..Default::default()
        }
    }

    fn codes(r: &UnitResult) -> Vec<&str> {
        r.notices.iter().map(|n| n.code).collect()
    }

    #[test]
    fn one_case_per_notice() {
        let caps = config::Caps::default();
        let mut hidden = unit("Texto.\n", &["seccion"], true);
        hidden.excluded = Some("oculta".into());
        let r = unit_result(&hidden, &caps, okf_bundle::Format::Pdf).unwrap();
        assert_eq!(
            (codes(&r), r.parents.len()),
            (vec!["excluded_by_policy"], 0)
        );

        let r = unit_result(
            &unit("<!-- okf-generated -->\nNota.\n", &["seccion"], true),
            &caps,
            okf_bundle::Format::Pdf,
        )
        .unwrap();
        assert_eq!((codes(&r), r.parents.len()), (vec!["no_text"], 0));

        let r = unit_result(
            &unit("Sin marcador.\n", &["seccion"], true),
            &caps,
            okf_bundle::Format::Pdf,
        )
        .unwrap();
        assert_eq!(codes(&r), ["coarse_citation"]);
        assert_eq!(r.notices[0].span_id.as_deref(), Some("seccion"));
        assert_eq!(
            r.parents[0].children[0].citations[0].cite.precision,
            block::Precision::Unit
        );

        let body = "Sin marcador.\n\n<!-- okf-source-span: b-1 -->\nCon marcador.\n";
        let r = unit_result(
            &unit(body, &["seccion", "b-1"], false),
            &caps,
            okf_bundle::Format::Pdf,
        )
        .unwrap();
        assert_eq!(codes(&r), ["uncitable_text"]);
        assert_eq!(r.parents[0].fragment.text, "Con marcador.");
    }
}
