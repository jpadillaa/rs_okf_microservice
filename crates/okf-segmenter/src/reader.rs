//! Lector Markdown común (especificación del segmentador, §4, pasos 2 y 3).
//!
//! Asocia cada marca `okf-source-span` u `okf-generated` al bloque siguiente antes de
//! limpiar el texto; dentro de código literal las marcas son texto. Descarta el bloque
//! generado, retira los delimitadores de énfasis, conserva el texto visible de los
//! enlaces y el texto alternativo de las imágenes, y quita las cercas del código sin
//! tocar su sangría.
use crate::block::{Block, Channel, Cite, Kind, Precision, Run, Span};
use anyhow::{Result, bail};
use okf_bundle::markdown::{GENERATED, SPAN_MARKER};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::{collections::HashMap, sync::Arc};

/// Aviso de una unidad.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub code: &'static str,
    pub detail: String,
    pub span_id: Option<String>,
}

/// Bloques elegibles de un concepto y los avisos de su lectura.
#[derive(Debug, Default)]
pub struct Read {
    pub blocks: Vec<Block>,
    /// Bloques citados con el localizador del concepto (`coarse_citation`).
    pub coarse: usize,
    /// Bloques omitidos por no tener localizador aplicable (`uncitable_text`).
    pub uncitable: usize,
}

/// Lee el cuerpo `body` de un concepto. `spans` resuelve los marcadores; `unit_span`
/// es el localizador del concepto, que puede citar con precisión `unit` un bloque sin
/// marcador propio. El primer encabezado que repite `title` es contexto, no texto.
pub fn read(
    body: &str,
    title: &str,
    spans: &HashMap<String, Arc<Span>>,
    unit_span: Option<&Arc<Span>>,
    flags: &[&'static str],
) -> Result<Read> {
    let mut out = Read::default();
    let mut pending_span: Option<String> = None;
    let mut generated = false;
    let mut first = true;
    let events: Vec<Event> = Parser::new_ext(body, Options::ENABLE_TABLES).collect();
    let mut i = 0;
    while i < events.len() {
        // Un bloque de nivel superior: de su Start a su End.
        let start = i;
        let mut depth = 0usize;
        loop {
            match &events[i] {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth -= 1,
                _ => {}
            }
            i += 1;
            if depth == 0 {
                break;
            }
        }
        let events = &events[start..i];
        if let Event::Start(Tag::HtmlBlock) = events[0] {
            let html: String = events
                .iter()
                .filter_map(|e| match e {
                    Event::Html(t) => Some(t.as_ref()),
                    _ => None,
                })
                .collect();
            for line in html.lines().map(str::trim) {
                if line == GENERATED {
                    generated = true;
                } else if let Some(id) = line
                    .strip_prefix(SPAN_MARKER)
                    .and_then(|r| r.strip_suffix(" -->"))
                {
                    pending_span = Some(id.trim().to_owned());
                }
            }
            continue;
        }
        let span_id = pending_span.take();
        let skip = std::mem::take(&mut generated);
        let Some((kind, text, breaks, columns)) = render(events) else {
            continue;
        };
        let was_first = std::mem::take(&mut first);
        if skip || text.trim().is_empty() {
            continue;
        }
        if was_first && matches!(kind, Kind::Heading(_)) && text == title.trim() {
            continue;
        }
        let cite = match &span_id {
            Some(id) => match spans.get(id) {
                Some(span) => Cite {
                    span: span.clone(),
                    precision: Precision::Span,
                    cell_range: None,
                    cell_record: None,
                },
                None => bail!("el marcador okf-source-span apunta a un localizador inexistente"),
            },
            None => match unit_span {
                Some(span) => {
                    out.coarse += 1;
                    Cite {
                        span: span.clone(),
                        precision: Precision::Unit,
                        cell_range: None,
                        cell_record: None,
                    }
                }
                None => {
                    out.uncitable += 1;
                    continue;
                }
            },
        };
        let origin = out.blocks.len();
        out.blocks.push(Block {
            kind,
            channel: Channel::Main,
            runs: vec![Run {
                start: 0,
                end: text.len(),
                cite: Arc::new(cite),
            }],
            text,
            breaks,
            columns,
            continued: false,
            flags: flags.to_vec(),
            origin,
        });
    }
    Ok(out)
}

type Rendered = (Kind, String, Vec<usize>, Vec<String>);

/// Texto definitivo de un bloque de nivel superior.
fn render(events: &[Event]) -> Option<Rendered> {
    let Event::Start(tag) = &events[0] else {
        return None;
    };
    let inner = &events[1..events.len() - 1];
    Some(match tag {
        Tag::Heading { level, .. } => (
            Kind::Heading(*level as u8),
            inline(inner).trim().to_owned(),
            Vec::new(),
            Vec::new(),
        ),
        Tag::Paragraph => (
            Kind::Prose,
            inline(inner).trim().to_owned(),
            Vec::new(),
            Vec::new(),
        ),
        Tag::BlockQuote(_) => (Kind::Prose, nested(inner), Vec::new(), Vec::new()),
        Tag::List(start) => {
            let mut lines = Vec::new();
            list(inner, *start, 0, &mut lines);
            let (text, breaks) = join_lines(&lines);
            (Kind::List, text, breaks, Vec::new())
        }
        Tag::CodeBlock(_) => {
            let mut text: String = inner
                .iter()
                .filter_map(|e| match e {
                    Event::Text(t) => Some(t.as_ref()),
                    _ => None,
                })
                .collect();
            if text.ends_with('\n') {
                text.pop();
            }
            let breaks = text.match_indices('\n').map(|(i, _)| i + 1).collect();
            (Kind::Code, text, breaks, Vec::new())
        }
        Tag::Table(_) => {
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut cell = None::<usize>;
            for (k, e) in inner.iter().enumerate() {
                match e {
                    Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => {
                        rows.push(Vec::new())
                    }
                    Event::Start(Tag::TableCell) => cell = Some(k + 1),
                    Event::End(TagEnd::TableCell) => {
                        if let (Some(from), Some(row)) = (cell.take(), rows.last_mut()) {
                            row.push(inline(&inner[from..k]).trim().to_owned());
                        }
                    }
                    _ => {}
                }
            }
            let columns = rows.first().cloned().unwrap_or_default();
            let lines: Vec<String> = rows.iter().map(|r| r.join(" | ")).collect();
            let (text, breaks) = join_lines(&lines);
            (Kind::Table, text, breaks, columns)
        }
        _ => return None,
    })
}

fn join_lines(lines: &[String]) -> (String, Vec<usize>) {
    let mut text = String::new();
    let mut breaks = Vec::new();
    for line in lines {
        if !text.is_empty() {
            text.push('\n');
            breaks.push(text.len());
        }
        text.push_str(line);
    }
    (text, breaks)
}

/// Texto de los elementos en línea: sin énfasis, con el texto de enlaces e imágenes. Las
/// vistas de página y de diapositiva que adjunta el conversor son metadatos: su texto
/// alternativo no es evidencia.
fn inline(events: &[Event]) -> String {
    let mut s = String::new();
    let mut image: Option<usize> = None;
    for e in events {
        match e {
            Event::Start(Tag::Image { .. }) => image = Some(s.len()),
            Event::End(TagEnd::Image) => {
                if let Some(from) = image.take()
                    && is_view(&s[from..])
                {
                    s.truncate(from);
                }
            }
            Event::Text(t) | Event::Code(t) => s.push_str(t),
            Event::SoftBreak | Event::HardBreak => s.push('\n'),
            _ => {}
        }
    }
    s
}

/// Texto alternativo de una vista que adjunta el conversor: «Vista de la página N» en
/// PDF y «Vista de la diapositiva N» en PPTX.
fn is_view(alt: &str) -> bool {
    ["Vista de la página ", "Vista de la diapositiva "]
        .iter()
        .filter_map(|p| alt.strip_prefix(p))
        .any(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Bloques anidados (una cita), uno por línea.
fn nested(events: &[Event]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut i = 0;
    while i < events.len() {
        let start = i;
        let mut depth = 0usize;
        loop {
            match &events[i] {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth = depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
            if depth == 0 || i >= events.len() {
                break;
            }
        }
        if let Some((_, text, _, _)) = render(&events[start..i])
            && !text.trim().is_empty()
        {
            lines.push(text);
        }
    }
    lines.join("\n")
}

/// Elementos de una lista con su viñeta o número, sangrados por nivel.
fn list(events: &[Event], start: Option<u64>, level: usize, out: &mut Vec<String>) {
    let mut number = start;
    let mut i = 0;
    while i < events.len() {
        if !matches!(events[i], Event::Start(Tag::Item)) {
            i += 1;
            continue;
        }
        let mut depth = 0usize;
        let from = i + 1;
        loop {
            match &events[i] {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth -= 1,
                _ => {}
            }
            i += 1;
            if depth == 0 {
                break;
            }
        }
        let item = &events[from..i - 1];
        let marker = match number {
            Some(n) => {
                number = Some(n + 1);
                format!("{n}. ")
            }
            None => "- ".to_owned(),
        };
        let indent = "  ".repeat(level);
        // Texto propio del elemento y sus listas anidadas.
        let mut own: Vec<&[Event]> = Vec::new();
        let mut sub: Vec<(Option<u64>, &[Event])> = Vec::new();
        let mut j = 0;
        let mut loose = Vec::new();
        while j < item.len() {
            let s = j;
            let mut d = 0usize;
            loop {
                match &item[j] {
                    Event::Start(_) => d += 1,
                    Event::End(_) => d = d.saturating_sub(1),
                    _ => {}
                }
                j += 1;
                if d == 0 || j >= item.len() {
                    break;
                }
            }
            match &item[s] {
                Event::Start(Tag::List(n)) => sub.push((*n, &item[s + 1..j - 1])),
                Event::Start(_) => own.push(&item[s..j]),
                _ => loose.push(&item[s..j]),
            }
        }
        let mut text = inline(&loose.concat());
        for block in own {
            let rendered = match render(block) {
                Some((_, t, _, _)) => t,
                None => continue,
            };
            if !text.is_empty() && !rendered.is_empty() {
                text.push('\n');
            }
            text.push_str(&rendered);
        }
        let text = text.trim().replace('\n', &format!("\n{indent}  "));
        out.push(format!("{indent}{marker}{text}"));
        for (n, events) in sub {
            list(events, n, level + 1, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(ids: &[&str]) -> HashMap<String, Arc<Span>> {
        ids.iter()
            .map(|id| {
                (
                    id.to_string(),
                    Arc::new(Span {
                        id: id.to_string(),
                        json: format!(r#"{{"id":"{id}"}}"#),
                        page: None,
                    }),
                )
            })
            .collect()
    }

    fn texts(r: &Read) -> Vec<&str> {
        r.blocks.iter().map(|b| b.text.as_str()).collect()
    }

    #[test]
    fn marks_apply_to_the_next_block_and_generated_blocks_are_dropped() {
        let md = "# Título\n\n<!-- okf-source-span: b-1 -->\nUn **párrafo** con [enlace](https://x.y) y `código`.\n\n<!-- okf-generated -->\n> Nota del conversor.\n\n<!-- okf-source-span: b-2 -->\n## Sub\n\n<!-- okf-source-span: b-3 -->\n```\n<!-- okf-generated -->\n    sangría\n```\n";
        let r = read(md, "Título", &spans(&["b-1", "b-2", "b-3"]), None, &[]).unwrap();
        assert_eq!(
            texts(&r),
            [
                "Un párrafo con enlace y código.",
                "Sub",
                "<!-- okf-generated -->\n    sangría"
            ]
        );
        assert_eq!(r.blocks[1].kind, Kind::Heading(2));
        assert_eq!(r.blocks[2].kind, Kind::Code);
        assert_eq!(r.blocks[0].runs[0].cite.span.id, "b-1");
        assert_eq!((r.coarse, r.uncitable), (0, 0));
    }

    #[test]
    fn unmarked_blocks_use_the_unit_locator_or_are_uncitable() {
        let md = "Sin marcador.\n\n<!-- okf-source-span: b-1 -->\nCon marcador.\n";
        let all = spans(&["b-1", "seccion"]);
        let unit = all["seccion"].clone();
        let r = read(md, "T", &all, Some(&unit), &[]).unwrap();
        assert_eq!(r.blocks[0].runs[0].cite.precision, Precision::Unit);
        assert_eq!(r.coarse, 1);
        let r = read(md, "T", &all, None, &[]).unwrap();
        assert_eq!((texts(&r), r.uncitable), (vec!["Con marcador."], 1));
        assert!(read("<!-- okf-source-span: x -->\nA\n", "T", &all, None, &[]).is_err());
    }

    #[test]
    fn page_and_slide_views_are_metadata_but_other_alt_text_is_evidence() {
        let md = "<!-- okf-source-span: u-1 -->\n![Vista de la página 1](../assets/pagina-001.png)\n<!-- okf-generated -->\n> Nota.\n\n<!-- okf-source-span: u-2 -->\n![Flujo de indexación](../assets/imagen-001.png)\n";
        let r = read(md, "T", &spans(&["u-1", "u-2"]), None, &[]).unwrap();
        assert_eq!(texts(&r), ["Flujo de indexación"]);
    }

    #[test]
    fn lists_and_tables_keep_their_rows() {
        let md = "<!-- okf-source-span: b-1 -->\n- uno\n- dos\n  - tres\n\n<!-- okf-source-span: b-2 -->\n| A | B |\n| --- | --- |\n| 1 | *2* |\n| 3 | 4 |\n";
        let r = read(md, "T", &spans(&["b-1", "b-2"]), None, &[]).unwrap();
        assert_eq!(texts(&r), ["- uno\n- dos\n  - tres", "A | B\n1 | 2\n3 | 4"]);
        assert_eq!(r.blocks[0].breaks, [6, 12]);
        assert_eq!(r.blocks[1].columns, ["A", "B"]);
    }
}
