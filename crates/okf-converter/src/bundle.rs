//! Piezas comunes del bundle OKF: incidencias, YAML, escritura del ZIP y validación.
use anyhow::Result;
pub(crate) use okf_bundle::markdown::{
    REF_CLOSE, REF_OPEN, REF_TEXT, UNRESOLVED, concept_spans, frontmatter, has_scheme, hex,
    link_targets, markdown_blocks, read_text,
};
use std::{fs, io::Write, path::Path as FsPath};
use zip::{ZipWriter, write::SimpleFileOptions};

/// `Loss` señala pérdida o incertidumbre sustantiva y vuelve `partial` el bundle;
/// `Note` se informa sin afectar el estado.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Severity {
    Loss,
    Note,
}

#[derive(Clone, Debug)]
pub(crate) struct Issue {
    pub(crate) severity: Severity,
    pub(crate) text: String,
}

impl Issue {
    pub(crate) fn loss(text: String) -> Self {
        Issue {
            severity: Severity::Loss,
            text,
        }
    }
    pub(crate) fn note(text: String) -> Self {
        Issue {
            severity: Severity::Note,
            text,
        }
    }
}

/// Comentario de revisión (formato clásico o moderno) con sus respuestas.
#[derive(Clone, Default, Debug)]
pub(crate) struct Comment {
    pub(crate) author: Option<String>,
    pub(crate) date: Option<String>,
    pub(crate) text: String,
    pub(crate) replies: Vec<Comment>,
}

/// Sección «Comentarios de revisión»: autor, fecha y texto, con las respuestas anidadas.
pub(crate) fn comments_markdown(comments: &[Comment]) -> String {
    fn line(c: &Comment, indent: &str) -> String {
        let mut head = format!(
            "{indent}- **{}**",
            escape_inline(c.author.as_deref().unwrap_or("Autor desconocido"))
        );
        if let Some(d) = &c.date {
            head.push_str(&format!(" · {d}"));
        }
        let text = c.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut out = format!("{head}: {}\n", escape_inline(&text));
        for r in &c.replies {
            out.push_str(&line(r, &format!("{indent}  ")));
        }
        out
    }
    let mut out = format!(
        "## Comentarios de revisión\n\n{}",
        crate::output::generated_note(
            "> Comentarios del archivo original; no forman parte del contenido presentado.\n\n"
        )
    );
    for c in comments {
        out.push_str(&line(c, ""));
    }
    out
}

/// «Bloque 4» o «Bloques 4–6, 11 y 19»: los tramos de tres o más unidades consecutivas
/// se abrevian.
pub(crate) fn units_phrase(singular: &str, plural: &str, ns: &[usize]) -> String {
    if let [n] = ns {
        return format!("{singular} {n}");
    }
    let mut parts = Vec::new();
    let mut start = 0;
    while start < ns.len() {
        let mut end = start;
        while end + 1 < ns.len() && ns[end + 1] == ns[end] + 1 {
            end += 1;
        }
        if end - start >= 2 {
            parts.push(format!("{}–{}", ns[start], ns[end]));
        } else {
            parts.extend(ns[start..=end].iter().map(usize::to_string));
        }
        start = end + 1;
    }
    let last = parts.pop().unwrap_or_default();
    if parts.is_empty() {
        format!("{plural} {last}")
    } else {
        format!("{plural} {} y {last}", parts.join(", "))
    }
}

pub(crate) fn table_markdown(rows: &[Vec<String>]) -> String {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut md = String::new();
    for (row_index, row) in rows.iter().enumerate() {
        md.push('|');
        for col in 0..cols {
            md.push(' ');
            md.push_str(row.get(col).map(String::as_str).unwrap_or(""));
            md.push_str(" |")
        }
        md.push('\n');
        if row_index == 0 {
            md.push('|');
            for _ in 0..cols {
                md.push_str(" --- |")
            }
            md.push('\n');
        }
    }
    md
}

/// Recorta en un límite de palabra y marca el corte con «…».
pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    format!("{}…", cut.trim_end())
}

/// Escapa los caracteres con significado en línea para Markdown/CommonMark.
pub(crate) fn escape_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '`' | '*' | '_' | '[' | ']' | '<') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Evita que una línea literal se interprete como encabezado, cita o lista.
pub(crate) fn escape_line_start(line: &str) -> String {
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    if trimmed.starts_with(['#', '>', '-', '+', '=']) {
        return format!("{indent}\\{trimmed}");
    }
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && matches!(trimmed[digits..].chars().next(), Some('.') | Some(')')) {
        return format!("{indent}{}\\{}", &trimmed[..digits], &trimmed[digits..]);
    }
    line.to_string()
}

pub(crate) const UNRESOLVED_TEXT: &str = "«[referencia interna no resuelta]»";
/// Destino de enlace que un lector entrega para una referencia interna sin destino; el
/// escritor del Markdown lo sustituye por el texto seguido de `UNRESOLVED`.
pub(crate) const UNRESOLVED_DEST: &str = "\u{1}";

/// Enlace interno pendiente de resolver, con el texto ya escrito en Markdown.
pub(crate) fn pending_link(dest: &str, text: &str) -> String {
    format!("{REF_OPEN}{dest}{REF_TEXT}{text}{REF_CLOSE}")
}

/// Sustituye cada enlace interno pendiente por lo que devuelve `f(destino, texto)`.
pub(crate) fn resolve_links(md: &str, mut f: impl FnMut(&str, &str) -> String) -> String {
    let mut out = String::with_capacity(md.len());
    let mut rest = md;
    while let Some(start) = rest.find(REF_OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + REF_OPEN.len_utf8()..];
        // Los lectores retiran estos caracteres del original (`ooxml::clean_text`); si
        // aun así llega una marca sin cerrar, se omite en lugar de abortar la conversión.
        let (Some(t), Some(c)) = (after.find(REF_TEXT), after.find(REF_CLOSE)) else {
            rest = after;
            continue;
        };
        out.push_str(&f(&after[..t], &after[t + REF_TEXT.len_utf8()..c]));
        rest = &after[c + REF_CLOSE.len_utf8()..];
    }
    out.push_str(rest);
    out
}

/// Observación sobre las restricciones que declara el propio original (plan 3, I7). El
/// servicio no las aplica: convierte el original y conserva los permisos recibidos.
pub(crate) fn restrictions_note(what: &[String]) -> Option<Issue> {
    (!what.is_empty()).then(|| {
        Issue::note(format!(
            "El original declara restricciones: {}; el conversor no las aplica: convierte el documento y conserva sin cambios los permisos recibidos con él (access)",
            what.join("; ")
        ))
    })
}

/// Tramos de la muestra con la que se decide si comprimir una entrada grande.
const PROBE_CHUNKS: usize = 128;
const PROBE_CHUNK: usize = 2 * 1024;

/// ¿Ahorraría Deflate menos del 5 % en `data`? Se comprime con el nivel más rápido una
/// muestra de 128 tramos de 2 KiB repartidos por la entrada (con tramos mayores, unos
/// pocos fragmentos compresibles la sesgan). Un JPEG, un PNG o un PDF de flujos
/// comprimidos apenas se reducen, y comprimirlos al escribir y descomprimirlos al
/// validar llegaba a ocupar dos tercios de la conversión.
fn incompressible(data: &[u8]) -> bool {
    if data.len() < PROBE_CHUNKS * PROBE_CHUNK {
        return false;
    }
    let step = (data.len() - PROBE_CHUNK) / (PROBE_CHUNKS - 1);
    let mut probe = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_level(Some(1));
    let compressed = probe.start_file("muestra", options).is_ok()
        && (0..PROBE_CHUNKS).all(|i| probe.write_all(&data[i * step..][..PROBE_CHUNK]).is_ok());
    match probe.finish() {
        Ok(out) if compressed => out.get_ref().len() * 100 >= PROBE_CHUNKS * PROBE_CHUNK * 95,
        _ => false,
    }
}

pub(crate) fn write_zip_file(zip: &mut ZipWriter<fs::File>, name: &str, data: &[u8]) -> Result<()> {
    let options = SimpleFileOptions::default();
    let options = if incompressible(data) {
        options.compression_method(zip::CompressionMethod::Stored)
    } else {
        options
    };
    zip.start_file(name, options)?;
    zip.write_all(data)?;
    Ok(())
}

/// Valida un bundle con las comprobaciones comunes y las de cada adaptador.
pub(crate) fn validate_bundle(path: &FsPath) -> Result<()> {
    okf_bundle::validate::bundle(path, &crate::format::Adapters)
}

pub(crate) fn utc_timestamp(seconds: i64) -> String {
    let utc = time::OffsetDateTime::from_unix_timestamp(seconds)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        utc.date(),
        utc.hour(),
        utc.minute(),
        utc.second()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use zip::ZipArchive;

    #[test]
    fn only_large_incompressible_entries_are_stored() {
        // Bytes de una cadena de SHA-256: indistinguibles de datos ya comprimidos.
        let mut noise = Vec::new();
        let mut block = Sha256::digest(b"semilla").to_vec();
        while noise.len() < 1024 * 1024 {
            block = Sha256::digest(&block).to_vec();
            noise.extend_from_slice(&block);
        }
        let text = "Un párrafo que se repite y Deflate reduce mucho.\n".repeat(30_000);
        assert!(incompressible(&noise));
        assert!(!incompressible(text.as_bytes()));
        assert!(!incompressible(&noise[..64 * 1024]));
        // La entrada sin comprimir se lee igual.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.zip");
        let mut z = ZipWriter::new(fs::File::create(&path).unwrap());
        write_zip_file(&mut z, "ruido.bin", &noise).unwrap();
        write_zip_file(&mut z, "texto.md", text.as_bytes()).unwrap();
        z.finish().unwrap();
        let mut z = ZipArchive::new(fs::File::open(&path).unwrap()).unwrap();
        let mut stored = Vec::new();
        let entry = z.by_name("ruido.bin").unwrap();
        assert_eq!(entry.compression(), zip::CompressionMethod::Stored);
        std::io::copy(&mut { entry }, &mut stored).unwrap();
        assert_eq!(stored, noise);
        assert_eq!(
            z.by_name("texto.md").unwrap().compression(),
            zip::CompressionMethod::Deflated
        );
    }

    #[test]
    fn blank_lines_inside_fences_do_not_start_unlocated_blocks() {
        for fence in ["```", "~~~~"] {
            let md = format!(
                "<!-- okf-source-span: u-1 -->\n{fence}\nfirst()\n\nsecond()\n{fence}\n\n<!-- okf-source-span: u-2 -->\nDespués.\n"
            );
            let blocks = markdown_blocks(&md);
            assert_eq!(blocks.len(), 2);
            assert!(blocks[0].contains("first()\n\nsecond()"));
            assert!(blocks[1].starts_with("<!-- okf-source-span: u-2 -->"));
        }
    }

    #[test]
    fn code_is_literal_but_links_after_it_are_still_checked() {
        let md = "[antes](antes.md)\n```python\nresult = funcs[0](kernel, args)\n[falso](ausente.md)\n```\n[después](despues.md)\n";
        assert_eq!(link_targets(md), ["antes.md", "despues.md"]);
        assert_eq!(
            link_targets("`` [literal](no.md) ` `` y `[otro](no.md)` [real](sí.md)"),
            ["sí.md"]
        );
        assert_eq!(
            link_targets("~~~~\n[x](no.md)\n~~~\n[y](no.md)\n~~~~\n[z](sí.md)"),
            ["sí.md"]
        );
        assert_eq!(
            link_targets("````\n```\n[x](no.md)\n````\n[y](sí.md)"),
            ["sí.md"]
        );
        assert!(link_targets("~~~\n[x](no.md)").is_empty());
        assert_eq!(link_targets("un ` sin cierre [x](sí.md)"), ["sí.md"]);
        assert_eq!(link_targets(r"\`[x](sí.md)\`"), ["sí.md"]);
    }

    #[test]
    fn link_targets_handle_angle_destinations_before_multibyte_text() {
        assert_eq!(
            link_targets("[a](<x (1).md>) y [b](y.md) \\](z.md) [c](<http://x>é"),
            ["x (1).md", "y.md", "http://x"]
        );
        // Antes, saltar un byte tras `>` cortaba `é` y entraba en pánico.
        assert_eq!(
            link_targets("[c](<http://x>é [d](w.md)"),
            ["http://x", "w.md"]
        );
    }
}
