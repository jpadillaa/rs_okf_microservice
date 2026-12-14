//! Lector Markdown común (especificación del segmentador, §4, pasos 2 y 3).
//!
//! Asocia cada marca `okf-source-span` u `okf-generated` al bloque siguiente antes de
//! limpiar el texto; dentro de código literal las marcas son texto. Descarta el bloque
//! generado, retira los delimitadores de énfasis, conserva el texto visible de los
//! enlaces y el texto alternativo de las imágenes, y quita las cercas del código sin
//! tocar su sangría.
use crate::block::{Block, Channel, Cite, Kind, Precision, Run, Span};
use crate::xlsx;
use anyhow::{Result, bail};
use okf_bundle::Format;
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
    /// Secciones auxiliares fuera de la selección editorial (`excluded_by_policy`).
    pub excluded: Vec<String>,
    /// El productor declara la diapositiva oculta: la unidad queda excluida.
    pub hidden: bool,
}

/// Sección auxiliar que el conversor escribe con un encabezado de nivel 2 sin marcador.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    /// Texto del cuerpo, en un canal.
    Body(Channel),
    /// Notas al pie o finales de DOCX: una nota por elemento, en `footnote`.
    Notes,
    /// Material de revisión: fuera de la selección editorial.
    Excluded,
    /// Navegación o vistas: metadatos, sin aviso.
    Metadata,
}

fn section(format: Format, heading: &str) -> Option<Section> {
    Some(match (format, heading) {
        (Format::Docx, "Notas al pie" | "Notas finales") => Section::Notes,
        (Format::Docx | Format::Pptx | Format::Xlsx, "Comentarios de revisión") => {
            Section::Excluded
        }
        (Format::Docx, "Revisiones pendientes" | "Texto oculto") => Section::Excluded,
        (Format::Pptx, "Contenido") => Section::Body(Channel::Main),
        (Format::Pptx, "Notas del presentador") => Section::Body(Channel::SpeakerNotes),
        (Format::Pptx, "Vista visual") => Section::Metadata,
        _ => return None,
    })
}

/// Nota DOCX pendiente de cita: su llamada (`[nota 2]`) y su texto.
struct Note {
    call: String,
    text: String,
}

/// Divide la lista de una sección de notas en notas, con su llamada.
fn notes(list: &str) -> Vec<Note> {
    let mut items: Vec<String> = Vec::new();
    for line in list.lines() {
        match line.strip_prefix("- ") {
            Some(item) => items.push(item.to_owned()),
            None => {
                if let Some(last) = items.last_mut() {
                    last.push('\n');
                    last.push_str(line.trim_start());
                }
            }
        }
    }
    items
        .into_iter()
        .filter_map(|item| {
            let close = item.find("] ")?;
            item.starts_with("[nota ").then(|| Note {
                call: item[..=close].to_owned(),
                text: item[close + 2..].trim().to_owned(),
            })
        })
        .filter(|n| !n.text.is_empty())
        .collect()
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
    format: Format,
) -> Result<Read> {
    let mut out = Read::default();
    let mut mode = Section::Body(Channel::Main);
    let mut pending_notes: Vec<Note> = Vec::new();
    let mut pending_span: Option<String> = None;
    let mut generated = false;
    let mut first = true;
    // Señales de OCR que declaran las notas generadas del PDF: las páginas transcritas
    // del concepto y el bloque que sigue a la nota de una imagen.
    let mut ocr_pages: Vec<u64> = Vec::new();
    let mut ocr_next = false;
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
        if skip {
            match ocr_note(&text) {
                Some(OcrNote::Pages(pages)) => ocr_pages.extend(pages),
                Some(OcrNote::Image) => ocr_next = true,
                None => {}
            }
            if format == Format::Pptx && text == "Diapositiva oculta en la presentación original."
            {
                out.hidden = true;
            }
            continue;
        }
        // Los encabezados de nivel 2 sin marcador que escribe el conversor abren una
        // sección auxiliar; los encabezados del original siempre llevan marcador.
        if let Kind::Heading(level) = kind
            && level <= 2
            && span_id.is_none()
        {
            if let Some(next) = section(format, text.trim()) {
                if next == Section::Excluded {
                    out.excluded.push(text.trim().to_owned());
                }
                mode = next;
                continue;
            }
            if level <= 2 {
                mode = Section::Body(Channel::Main);
            }
        }
        let channel = match mode {
            Section::Body(channel) => channel,
            Section::Excluded | Section::Metadata => continue,
            Section::Notes => {
                if kind == Kind::List {
                    pending_notes.extend(notes(&text));
                }
                continue;
            }
        };
        if text.trim().is_empty() {
            continue;
        }
        let ocr_block = std::mem::take(&mut ocr_next);
        if was_first && matches!(kind, Kind::Heading(_)) && text == title.trim() {
            continue;
        }
        // XLSX: solo aportan texto las regiones marcadas, fila a fila; lo demás (resumen,
        // fórmulas, gráficos, celdas combinadas, enlaces) es navegación. Los encabezados
        // quedan como contexto de las filas que introducen.
        if format == Format::Xlsx {
            let block = |kind, text: String, runs| Block {
                kind,
                channel,
                text,
                runs,
                breaks: Vec::new(),
                columns: Vec::new(),
                continued: false,
                flags: flags.to_vec(),
                origin: 0,
            };
            let rows = match (&span_id, kind) {
                (None, Kind::Heading(_)) => match unit_span {
                    Some(span) => vec![block(
                        kind,
                        text.clone(),
                        vec![Run {
                            start: 0,
                            end: text.len(),
                            cite: Arc::new(Cite {
                                span: span.clone(),
                                precision: Precision::Unit,
                                cell_range: None,
                                cell_record: None,
                            }),
                        }],
                    )],
                    None => Vec::new(),
                },
                (None, _) => Vec::new(),
                (Some(id), _) => {
                    let Some(span) = spans.get(id) else {
                        bail!("el marcador okf-source-span apunta a un localizador inexistente");
                    };
                    match kind {
                        Kind::Table => {
                            xlsx::table_rows(&table_cells(&events[1..events.len() - 1]), span)
                        }
                        Kind::List => xlsx::list_rows(&list_items(&text), span),
                        _ => Vec::new(),
                    }
                }
            };
            for mut b in rows {
                b.origin = out.blocks.len();
                out.blocks.push(b);
            }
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
            channel,
            runs: vec![Run {
                start: 0,
                end: text.len(),
                cite: Arc::new(cite),
            }],
            text,
            breaks,
            columns,
            continued: false,
            flags: if ocr_block {
                with_ocr(flags)
            } else {
                flags.to_vec()
            },
            origin,
        });
    }
    // XLSX: un encabezado sin filas detrás no aporta texto.
    if format == Format::Xlsx {
        let keep: Vec<bool> = (0..out.blocks.len())
            .map(|i| {
                !matches!(out.blocks[i].kind, Kind::Heading(_))
                    || out.blocks[i + 1..]
                        .iter()
                        .find(|b| !matches!(b.kind, Kind::Heading(_)))
                        .is_some_and(|b| b.kind == Kind::Row)
            })
            .collect();
        let mut k = keep.into_iter();
        out.blocks.retain(|_| k.next().unwrap_or(false));
        for (i, b) in out.blocks.iter_mut().enumerate() {
            b.origin = i;
        }
    }
    // Una nota cita el bloque que contiene su llamada si es el único que la contiene;
    // si no, el localizador del concepto.
    for note in pending_notes {
        let holders: Vec<&Block> = out
            .blocks
            .iter()
            .filter(|b| b.channel == Channel::Main && b.text.contains(&note.call))
            .collect();
        let cite = match holders.as_slice() {
            [one]
                if one.text.matches(&note.call).count() == 1
                    && one
                        .runs
                        .first()
                        .is_some_and(|r| r.cite.precision == Precision::Span) =>
            {
                one.runs[0].cite.clone()
            }
            _ => match unit_span {
                Some(span) => {
                    out.coarse += 1;
                    Arc::new(Cite {
                        span: span.clone(),
                        precision: Precision::Unit,
                        cell_range: None,
                        cell_record: None,
                    })
                }
                None => {
                    out.uncitable += 1;
                    continue;
                }
            },
        };
        let origin = out.blocks.len();
        out.blocks.push(Block {
            kind: Kind::Prose,
            channel: Channel::Footnote,
            runs: vec![Run {
                start: 0,
                end: note.text.len(),
                cite,
            }],
            text: note.text,
            breaks: Vec::new(),
            columns: Vec::new(),
            continued: false,
            flags: flags.to_vec(),
            origin,
        });
    }
    // Una diapositiva con solo un título explícito produce un fragmento con ese título,
    // citado con la diapositiva.
    if format == Format::Pptx
        && out.blocks.is_empty()
        && !out.hidden
        && !flags.contains(&"title_inferred")
        && !is_untitled(title)
        && let Some(span) = unit_span
        && !title.trim().is_empty()
    {
        out.coarse += 1;
        let text = title.trim().to_owned();
        out.blocks.push(Block {
            kind: Kind::Prose,
            channel: Channel::Main,
            runs: vec![Run {
                start: 0,
                end: text.len(),
                cite: Arc::new(Cite {
                    span: span.clone(),
                    precision: Precision::Unit,
                    cell_range: None,
                    cell_record: None,
                }),
            }],
            text,
            breaks: Vec::new(),
            columns: Vec::new(),
            continued: false,
            flags: flags.to_vec(),
            origin: 0,
        });
    }
    // La señal de OCR de las páginas se conserva con su alcance: los bloques cuya
    // evidencia está en esas páginas.
    if !ocr_pages.is_empty() {
        for block in &mut out.blocks {
            let on_ocr_page = block.runs.iter().any(|r| {
                r.cite
                    .span
                    .pages
                    .is_some_and(|(a, b)| ocr_pages.iter().any(|p| (a..=b).contains(p)))
            });
            if on_ocr_page && !block.flags.contains(&"ocr") {
                block.flags = with_ocr(&block.flags);
            }
        }
    }
    Ok(out)
}

/// Título que el conversor pone a una diapositiva sin título: «Diapositiva N (sin título
/// explícito)».
fn is_untitled(title: &str) -> bool {
    title
        .strip_prefix("Diapositiva ")
        .and_then(|r| r.split_once(' '))
        .is_some_and(|(n, rest)| {
            n.bytes().all(|b| b.is_ascii_digit()) && rest == "(sin título explícito)"
        })
}

fn with_ocr(flags: &[&'static str]) -> Vec<&'static str> {
    let mut f = flags.to_vec();
    if !f.contains(&"ocr") {
        f.push("ocr");
    }
    f
}

/// Nota generada del PDF que declara texto de OCR.
#[derive(Debug, PartialEq, Eq)]
enum OcrNote {
    /// «El texto de la página 2 procede de OCR…»: páginas transcritas del concepto.
    Pages(Vec<u64>),
    /// «El texto que sigue se reconoció en esta imagen con OCR…»: el bloque siguiente.
    Image,
}

fn ocr_note(text: &str) -> Option<OcrNote> {
    if text.starts_with("El texto que sigue se reconoció en esta imagen con OCR") {
        return Some(OcrNote::Image);
    }
    let list = text.strip_prefix("El texto de ")?;
    let (list, origin) = list.split_once(" procede de ")?;
    if !origin.contains("OCR") {
        return None;
    }
    // «la página 2», «las páginas 1 y 2», «las páginas 1 a 3, 5 y 7».
    let words: Vec<&str> = list.split([' ', ',']).filter(|w| !w.is_empty()).collect();
    let mut pages = Vec::new();
    let mut k = 0;
    while k < words.len() {
        if let Ok(a) = words[k].parse::<u64>() {
            if words.get(k + 1) == Some(&"a")
                && let Some(Ok(b)) = words.get(k + 2).map(|w| w.parse::<u64>())
            {
                pages.extend(a..=b);
                k += 3;
                continue;
            }
            pages.push(a);
        }
        k += 1;
    }
    (!pages.is_empty()).then_some(OcrNote::Pages(pages))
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
            let rows = table_cells(inner);
            let columns = rows.first().cloned().unwrap_or_default();
            let lines: Vec<String> = rows.iter().map(|r| r.join(" | ")).collect();
            let (text, breaks) = join_lines(&lines);
            (Kind::Table, text, breaks, columns)
        }
        _ => return None,
    })
}

/// Celdas de una tabla, fila a fila, con la de encabezado primero.
pub(crate) fn table_cells(inner: &[Event]) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut cell = None::<usize>;
    for (k, e) in inner.iter().enumerate() {
        match e {
            Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => rows.push(Vec::new()),
            Event::Start(Tag::TableCell) => cell = Some(k + 1),
            Event::End(TagEnd::TableCell) => {
                if let (Some(from), Some(row)) = (cell.take(), rows.last_mut()) {
                    row.push(inline(&inner[from..k]).trim().to_owned());
                }
            }
            _ => {}
        }
    }
    rows
}

/// Primera tabla después del encabezado `heading` de un cuerpo Markdown.
pub fn table_after(body: &str, heading: &str) -> Option<Vec<Vec<String>>> {
    let events: Vec<Event> = Parser::new_ext(body, Options::ENABLE_TABLES).collect();
    let mut in_heading = None::<usize>;
    let mut found = false;
    for (k, e) in events.iter().enumerate() {
        match e {
            Event::Start(Tag::Heading { .. }) => in_heading = Some(k + 1),
            Event::End(TagEnd::Heading(_)) => {
                if let Some(from) = in_heading.take() {
                    found = inline(&events[from..k]).trim() == heading;
                }
            }
            Event::Start(Tag::Table(_)) if found => {
                let end = events[k..]
                    .iter()
                    .position(|e| matches!(e, Event::End(TagEnd::Table)))?;
                return Some(table_cells(&events[k + 1..k + end]));
            }
            _ => {}
        }
    }
    None
}

/// Elementos de una lista ya escrita: una línea `- ` o `N. ` abre uno; las sangradas lo
/// continúan.
fn list_items(text: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for line in text.lines() {
        let item = line.strip_prefix("- ").or_else(|| {
            let (n, rest) = line.split_once(". ")?;
            n.bytes().all(|b| b.is_ascii_digit()).then_some(rest)
        });
        match (item, items.last_mut()) {
            (Some(item), _) => items.push(item.to_owned()),
            (None, Some(last)) => {
                last.push('\n');
                last.push_str(line.trim_start());
            }
            (None, None) => items.push(line.to_owned()),
        }
    }
    items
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

/// Texto alternativo que escribe el conversor para una vista o una imagen sin
/// descripción propia: «Vista de la página N» e «Imagen de la página N» en PDF, y «Vista
/// de la diapositiva N» e «Imagen K de la diapositiva N» en PPTX. Es una descripción
/// automática, no evidencia.
fn is_view(alt: &str) -> bool {
    let number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    [
        "Vista de la página ",
        "Vista de la diapositiva ",
        "Imagen de la página ",
    ]
    .iter()
    .filter_map(|p| alt.strip_prefix(p))
    .any(number)
        || alt
            .strip_prefix("Imagen ")
            .and_then(|r| r.split_once(" de la diapositiva "))
            .is_some_and(|(a, b)| number(a) && number(b))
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
                        pages: None,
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
        let r = read(
            md,
            "Título",
            &spans(&["b-1", "b-2", "b-3"]),
            None,
            &[],
            Format::Pdf,
        )
        .unwrap();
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
        let r = read(md, "T", &all, Some(&unit), &[], Format::Pdf).unwrap();
        assert_eq!(r.blocks[0].runs[0].cite.precision, Precision::Unit);
        assert_eq!(r.coarse, 1);
        let r = read(md, "T", &all, None, &[], Format::Pdf).unwrap();
        assert_eq!((texts(&r), r.uncitable), (vec!["Con marcador."], 1));
        assert!(
            read(
                "<!-- okf-source-span: x -->\nA\n",
                "T",
                &all,
                None,
                &[],
                Format::Pdf
            )
            .is_err()
        );
    }

    #[test]
    fn page_and_slide_views_are_metadata_but_other_alt_text_is_evidence() {
        let md = "<!-- okf-source-span: u-1 -->\n![Vista de la página 1](../assets/pagina-001.png)\n<!-- okf-generated -->\n> Nota.\n\n<!-- okf-source-span: u-2 -->\n![Flujo de indexación](../assets/imagen-001.png)\n";
        let r = read(md, "T", &spans(&["u-1", "u-2"]), None, &[], Format::Pdf).unwrap();
        assert_eq!(texts(&r), ["Flujo de indexación"]);
    }

    #[test]
    fn pdf_ocr_notes_flag_their_pages_and_the_transcribed_image_block() {
        let mut all = spans(&["u-1", "u-2", "u-3", "u-4"]);
        for (id, pages) in [
            ("u-1", (1, 1)),
            ("u-2", (2, 2)),
            ("u-3", (2, 3)),
            ("u-4", (4, 4)),
        ] {
            let s = Arc::get_mut(all.get_mut(id).unwrap()).unwrap();
            s.pages = Some(pages);
        }
        let md = "# T\n\n<!-- okf-generated -->\n> El texto de las páginas 2 a 3 procede de OCR local del servicio (confianza media 98 %) y su exactitud no se ha verificado.\n\n<!-- okf-source-span: u-1 -->\nDigital.\n\n<!-- okf-source-span: u-2 -->\nEscaneado.\n\n<!-- okf-source-span: u-3 -->\n![Imagen de la página 3](../assets/pagina-003-imagen-01.png)\n<!-- okf-generated -->\n> El texto que sigue se reconoció en esta imagen con OCR local (confianza media 100 %).\n\n<!-- okf-source-span: u-4 -->\nTexto de la imagen.\n";
        let r = read(md, "T", &all, None, &[], Format::Pdf).unwrap();
        let got: Vec<(&str, bool)> = r
            .blocks
            .iter()
            .map(|b| (b.text.as_str(), b.flags.contains(&"ocr")))
            .collect();
        assert_eq!(
            got,
            [
                ("Digital.", false),
                ("Escaneado.", true),
                ("Texto de la imagen.", true)
            ]
        );
        assert_eq!(
            ocr_note(
                "El texto de la página 2 y de las páginas 4, 6 y 7 procede de la capa de OCR previo del PDF"
            ),
            Some(OcrNote::Pages(vec![2, 4, 6, 7]))
        );
    }

    #[test]
    fn lists_and_tables_keep_their_rows() {
        let md = "<!-- okf-source-span: b-1 -->\n- uno\n- dos\n  - tres\n\n<!-- okf-source-span: b-2 -->\n| A | B |\n| --- | --- |\n| 1 | *2* |\n| 3 | 4 |\n";
        let r = read(md, "T", &spans(&["b-1", "b-2"]), None, &[], Format::Pdf).unwrap();
        assert_eq!(texts(&r), ["- uno\n- dos\n  - tres", "A | B\n1 | 2\n3 | 4"]);
        assert_eq!(r.blocks[0].breaks, [6, 12]);
        assert_eq!(r.blocks[1].columns, ["A", "B"]);
    }
}
