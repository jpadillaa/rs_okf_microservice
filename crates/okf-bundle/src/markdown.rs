//! Lectura del Markdown y del frontmatter de un bundle: marcas del perfil, enlaces,
//! bloques, localizadores y entradas del ZIP.
use crate::error::{Cause, rejection};
use crate::reject;
use anyhow::{Context, Result, bail};
use std::{fs, io::Read};
use yaml_serde::Value as YamlValue;
use zip::ZipArchive;

/// Archivo de localizadores de bloque de un concepto: `contenido/x.md` →
/// `contenido/x.spans.json`.
pub fn block_spans_path(concept: &str) -> String {
    format!("{}.spans.json", concept.trim_end_matches(".md"))
}

/// Marcador de una nota escrita por el conversor (plan 3, I8): se aplica solo al bloque
/// siguiente, como `okf-source-span`, para que un consumidor la distinga del texto
/// extraído.
pub const GENERATED: &str = "<!-- okf-generated -->";

/// Padre de los conceptos de primer nivel.
pub const DOCUMENT: &str = "documento.md";

/// Marca que sigue al texto de una referencia interna sin destino (plan 3, I5), tal como
/// se escribe en Markdown y tal como se lee.
pub const UNRESOLVED: &str = "\\[referencia interna no resuelta\\]";

/// Enlace interno que se resuelve al escribir el concepto, cuando ya se sabe qué concepto
/// contiene cada destino: `REF_OPEN destino REF_TEXT texto REF_CLOSE`. XML 1.0 no admite
/// estos caracteres de control y los lectores los retiran del texto del original
/// (`ooxml::clean_text`), aunque llegue como `&#2;` o como byte crudo.
pub const REF_OPEN: char = '\u{2}';

pub const REF_TEXT: char = '\u{3}';

pub const REF_CLOSE: char = '\u{4}';

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|v| format!("{v:02x}")).collect()
}

/// Localizadores de un concepto: los de su frontmatter y, si declara `block_spans`
/// (perfil 1.17.0), los de bloque de ese archivo, que debe ser el suyo
/// (`<concepto>.spans.json`), estar en el bundle y nombrar al concepto.
pub fn concept_spans(
    z: &mut ZipArchive<fs::File>,
    names: &std::collections::HashSet<String>,
    name: &str,
    fm: &YamlValue,
) -> Result<Vec<YamlValue>> {
    let mut spans: Vec<YamlValue> = fm
        .get("source_spans")
        .and_then(YamlValue::as_sequence)
        .cloned()
        .unwrap_or_default();
    let Some(declared) = fm.get("block_spans") else {
        return Ok(spans);
    };
    let file = block_spans_path(name);
    if declared.as_str() != Some(format!("/{file}").as_str()) || !names.contains(&file) {
        reject!(
            Cause::InvalidLocator,
            "{name}: block_spans no es su archivo de localizadores /{file}"
        )
    }
    let json: serde_json::Value = serde_json::from_str(&read_text(z, &file)?)
        .map_err(|_| rejection(Cause::InvalidLocator, format!("{file} no es JSON válido")))?;
    if json.get("concept").and_then(serde_json::Value::as_str) != Some(name) {
        reject!(
            Cause::InvalidLocator,
            "{file} no declara el concepto {name}"
        )
    }
    let Some(blocks) = json
        .get("source_spans")
        .and_then(serde_json::Value::as_array)
        .filter(|b| !b.is_empty())
    else {
        reject!(
            Cause::InvalidLocator,
            "{file} no tiene una lista de localizadores"
        )
    };
    for block in blocks {
        spans.push(yaml_serde::to_value(block)?);
    }
    Ok(spans)
}

pub fn frontmatter(md: &str) -> Result<YamlValue> {
    if !md.starts_with("---\n") {
        bail!("concepto sin frontmatter")
    };
    let rest = &md[4..];
    let end = rest.find("\n---\n").context("frontmatter sin cierre")?;
    Ok(yaml_serde::from_str(&rest[..end])?)
}

/// Ruta normalizada dentro del bundle de un destino de enlace local; `None` para
/// enlaces externos o anclas del mismo documento.
pub fn local_target(entry: &str, target: &str) -> Option<String> {
    if target.is_empty() || has_scheme(target) {
        return None;
    }
    let t = target.split('#').next().unwrap_or("");
    if t.is_empty() {
        return None;
    }
    let raw = if t.starts_with('/') {
        t.trim_start_matches('/').to_string()
    } else {
        format!(
            "{}/{}",
            entry.rsplit_once('/').map(|x| x.0).unwrap_or(""),
            t
        )
    };
    let mut p = Vec::new();
    for c in raw.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                p.pop();
            }
            x => p.push(x),
        }
    }
    Some(p.join("/"))
}

/// ¿Empieza el destino por un esquema de URI (`https:`, `mailto:`, `file:`…)? Entonces
/// apunta fuera del bundle.
pub fn has_scheme(target: &str) -> bool {
    target.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// Marcador de pasaje del perfil: `<!-- okf-source-span: ID -->`.
pub const SPAN_MARKER: &str = "<!-- okf-source-span: ";

/// Destinos de los enlaces Markdown de un texto, sin los `<` `>` que admiten paréntesis.
/// Los bloques y tramos de código y `\](` son texto literal, no enlaces.
pub fn link_targets(md: &str) -> Vec<&str> {
    let mut targets = Vec::new();
    let code = code_ranges(md);
    let mut pos = 0;
    while let Some(start) = md[pos..].find("](") {
        let s = pos + start + 2;
        if let Some(range) = code.iter().find(|r| r.contains(&(s - 2))) {
            pos = range.end;
            continue;
        }
        if md[..pos + start].ends_with('\\') {
            pos = s;
            continue;
        }
        // (fin del destino, siguiente posición): tras `>` se sigue leyendo desde ahí,
        // sin suponer que viene `)`, que podría no ser el siguiente byte.
        let close = if md[s..].starts_with('<') {
            md[s..].find('>').map(|i| (i + 1, i + 1))
        } else {
            md[s..].find(')').map(|i| (i, i + 1))
        };
        let Some((end, next)) = close else { break };
        targets.push(
            md[s..s + end]
                .trim()
                .trim_start_matches('<')
                .trim_end_matches('>'),
        );
        pos = s + next;
    }
    targets
}

/// Rangos de código literal: cercas Markdown de al menos tres acentos graves o
/// virgulillas, y tramos inline cerrados por el mismo número de acentos graves.
/// Conserva los offsets del texto para devolver destinos prestados, sin copiar el PDF.
pub fn code_ranges(md: &str) -> Vec<std::ops::Range<usize>> {
    let mut fences = Vec::new();
    let mut open: Option<(usize, u8, usize)> = None;
    let mut offset = 0;
    for line in md.split_inclusive('\n') {
        let text = line.trim_start_matches(' ');
        let indent = line.len() - text.len();
        let byte = text.as_bytes().first().copied().unwrap_or(0);
        let count = text.bytes().take_while(|b| *b == byte).count();
        if indent <= 3 && matches!(byte, b'`' | b'~') && count >= 3 {
            match open {
                Some((start, marker, len))
                    if byte == marker && count >= len && text[count..].trim().is_empty() =>
                {
                    fences.push(start..offset + line.len());
                    open = None;
                }
                None if byte != b'`' || !text[count..].contains('`') => {
                    open = Some((offset, byte, count));
                }
                _ => {}
            }
        }
        offset += line.len();
    }
    if let Some((start, _, _)) = open {
        fences.push(start..md.len());
    }
    let mut ranges = Vec::new();
    let mut pos = 0;
    for fence in fences.iter().chain(std::iter::once(&(md.len()..md.len()))) {
        while pos < fence.start {
            let Some(start) = md[pos..fence.start].find('`').map(|i| pos + i) else {
                break;
            };
            let len = md[start..fence.start]
                .bytes()
                .take_while(|b| *b == b'`')
                .count();
            pos = start + len;
            // Un acento escapado no abre código. Dentro del código las barras son
            // literales y no impiden que el acento cierre el tramo.
            if md[..start]
                .bytes()
                .rev()
                .take_while(|b| *b == b'\\')
                .count()
                % 2
                == 1
            {
                continue;
            }
            let mut next = pos;
            while next < fence.start {
                let Some(end) = md[next..fence.start].find('`').map(|i| next + i) else {
                    break;
                };
                let n = md[end..fence.start]
                    .bytes()
                    .take_while(|b| *b == b'`')
                    .count();
                next = end + n;
                if n == len {
                    ranges.push(start..next);
                    pos = next;
                    break;
                }
            }
        }
        if !fence.is_empty() {
            ranges.push(fence.clone());
        }
        pos = fence.end;
    }
    ranges
}

/// Bloques separados por líneas vacías fuera del código literal. Las líneas vacías
/// de un listado pertenecen al mismo bloque y al mismo marcador de procedencia.
pub fn markdown_blocks(md: &str) -> Vec<&str> {
    let code = code_ranges(md);
    let mut blocks = Vec::new();
    let mut start = 0;
    for (i, _) in md.match_indices("\n\n") {
        if code.iter().any(|r| r.contains(&(i + 1))) {
            continue;
        }
        let block = md[start..i].trim();
        if !block.is_empty() {
            blocks.push(block);
        }
        start = i + 2;
    }
    let last = md[start..].trim();
    if !last.is_empty() {
        blocks.push(last);
    }
    blocks
}

/// Contenido de texto de una entrada del bundle.
pub fn read_text(z: &mut ZipArchive<fs::File>, name: &str) -> Result<String> {
    let mut s = String::new();
    z.by_name(name)?.read_to_string(&mut s)?;
    Ok(s)
}
