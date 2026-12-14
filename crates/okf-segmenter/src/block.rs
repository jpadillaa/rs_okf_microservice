//! Representación interna de bloques y su corte (especificación del segmentador, §4,
//! pasos 3, 4 y 7).
//!
//! Un bloque guarda su texto definitivo y, aparte, los tramos de evidencia con su cita.
//! Lo que queda fuera de un tramo es presentación (separadores). Los adaptadores de
//! formato producen bloques; el motor común los agrupa y los parte.
use std::sync::Arc;
use tiktoken_rs::cl100k_base_singleton;

/// Tokens de `text` con `cl100k_base` y codificación ordinaria: una cadena que coincide
/// con un token especial se cuenta como texto.
pub fn tokens(text: &str) -> usize {
    cl100k_base_singleton().encode_ordinary(text).len()
}

/// Canal de un fragmento.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channel {
    Main,
    Footnote,
    SpeakerNotes,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Main => "main",
            Channel::Footnote => "footnote",
            Channel::SpeakerNotes => "speaker_notes",
        }
    }
}

/// Precisión de una cita.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Precision {
    /// Un bloque, una forma o una región identificada.
    Span,
    /// Solo el concepto completo.
    Unit,
    /// Una celda o subrango de Excel demostrado.
    Cell,
}

impl Precision {
    pub fn as_str(self) -> &'static str {
        match self {
            Precision::Span => "span",
            Precision::Unit => "unit",
            Precision::Cell => "cell",
        }
    }
}

/// Localizador OKF, como objeto JSON compacto con los campos y el orden del bundle.
#[derive(Debug, PartialEq, Eq)]
pub struct Span {
    pub id: String,
    pub json: String,
    /// Páginas físicas `from` y `to` de un localizador `pdf_pages`.
    pub pages: Option<(u64, u64)>,
}

/// Evidencia de un tramo de texto.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cite {
    pub span: Arc<Span>,
    pub precision: Precision,
    /// Celda o subrango A1, con precisión `cell`.
    pub cell_range: Option<String>,
    /// Registro JSONL de la celda, como JSON compacto.
    pub cell_record: Option<Arc<str>>,
}

/// Tramo de evidencia `[start, end)` del texto de un bloque.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub start: usize,
    pub end: usize,
    pub cite: Arc<Cite>,
}

/// Clase editorial de un bloque.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Encabezado de subapartado, de nivel 1 a 6.
    Heading(u8),
    /// Párrafo, cita o cualquier texto corrido.
    Prose,
    /// Lista: se parte primero por elementos.
    List,
    /// Tabla: hijos propios; se parte por filas y lleva sus encabezados.
    Table,
    /// Código literal: hijos propios; se parte por líneas.
    Code,
    /// Fila de datos de una región XLSX: un hijo propio aunque quede por debajo del
    /// mínimo; se parte por celdas y lleva sus encabezados.
    Row,
}

/// Bloque elegible, o una parte suya tras un corte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub kind: Kind,
    pub channel: Channel,
    pub text: String,
    pub runs: Vec<Run>,
    /// Inicios de fila, elemento o línea (después de un LF), en bytes de `text`.
    pub breaks: Vec<usize>,
    /// Encabezados de columna de una tabla.
    pub columns: Vec<String>,
    /// Es una parte posterior de una tabla dividida: su cabecera va en `columns`.
    pub continued: bool,
    pub flags: Vec<&'static str>,
    /// Identidad del bloque de origen: las partes de un mismo bloque la comparten.
    pub origin: usize,
}

impl Block {
    /// Primera página física de la evidencia, para adelantar cortes en PDF.
    pub fn page(&self) -> Option<u64> {
        self.runs
            .first()
            .and_then(|r| r.cite.span.pages)
            .map(|p| p.0)
    }

    /// Parte `[a, b)` del bloque, con sus tramos y cortes desplazados.
    fn slice(&self, a: usize, b: usize, continued: bool) -> Block {
        Block {
            kind: self.kind,
            channel: self.channel,
            text: self.text[a..b].to_owned(),
            runs: self
                .runs
                .iter()
                .filter(|r| r.end > a && r.start < b)
                .map(|r| Run {
                    start: r.start.max(a) - a,
                    end: r.end.min(b) - a,
                    cite: r.cite.clone(),
                })
                .collect(),
            breaks: self
                .breaks
                .iter()
                .filter(|&&x| x > a && x < b)
                .map(|&x| x - a)
                .collect(),
            columns: self.columns.clone(),
            continued,
            flags: self.flags.clone(),
            origin: self.origin,
        }
    }

    /// Paso 7: parte el bloque en piezas de hasta `max` tokens. Conserva el prefijo más
    /// largo que cabe, primero por filas, elementos o líneas; después en el último
    /// espacio que cabe y, en su ausencia, entre caracteres. Cada parte conserva la cita
    /// del tramo al que pertenece.
    pub fn split(self, max: usize) -> Vec<Block> {
        let mut parts = Vec::new();
        let mut rest = self;
        while tokens(&rest.text) > max {
            let text = &rest.text;
            // Límite del prefijo: crece hasta que deja de caber, para no contar textos
            // enormes enteros.
            let mut hi = (max * 8).min(text.len());
            while hi < text.len() && tokens(prefix(text, hi)) <= max {
                hi = (hi * 2).min(text.len());
            }
            let hi = floor_boundary(text, hi);
            let lines: Vec<(usize, usize)> = rest
                .breaks
                .iter()
                .filter(|&&b| b <= hi && b > 0)
                .map(|&b| (b - 1, b))
                .collect();
            let spaces: Vec<(usize, usize)> = text[..hi]
                .char_indices()
                .filter(|&(i, c)| {
                    (c == ' ' || c == '\n')
                        && i > 0
                        && !text[..i].ends_with(|p: char| p.is_whitespace())
                })
                .map(|(i, c)| (i, i + c.len_utf8()))
                .collect();
            let fits = |cut: &(usize, usize)| cut.0 > 0 && tokens(&text[..cut.0]) <= max;
            let cut = last_fitting(&lines, fits)
                .or_else(|| last_fitting(&spaces, fits))
                .unwrap_or_else(|| {
                    let chars: Vec<(usize, usize)> = text[..hi]
                        .char_indices()
                        .skip(1)
                        .map(|(i, _)| (i, i))
                        .collect();
                    last_fitting(&chars, fits).unwrap_or_else(|| {
                        let first = text.chars().next().map_or(text.len(), char::len_utf8);
                        (first, first)
                    })
                });
            let len = rest.text.len();
            let continued = rest.continued || matches!(rest.kind, Kind::Table | Kind::Row);
            let head = rest.slice(0, cut.0, rest.continued);
            let tail = rest.slice(cut.1, len, continued);
            if !head.text.trim().is_empty() {
                parts.push(head);
            }
            rest = tail;
            if rest.text.is_empty() {
                return parts;
            }
        }
        if !rest.text.trim().is_empty() {
            parts.push(rest);
        }
        parts
    }
}

fn prefix(text: &str, at: usize) -> &str {
    &text[..floor_boundary(text, at)]
}

fn floor_boundary(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Último corte que cabe, por búsqueda binaria sobre cortes ordenados.
fn last_fitting(
    cuts: &[(usize, usize)],
    fits: impl Fn(&(usize, usize)) -> bool,
) -> Option<(usize, usize)> {
    let (mut lo, mut hi) = (0, cuts.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if fits(&cuts[mid]) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    (lo > 0).then(|| cuts[lo - 1])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn cite(id: &str) -> Arc<Cite> {
        Arc::new(Cite {
            span: Arc::new(Span {
                id: id.into(),
                json: format!(
                    r#"{{"id":"{id}","source_id":"original","kind":"docx_blocks","from":1,"to":1}}"#
                ),
                pages: None,
            }),
            precision: Precision::Span,
            cell_range: None,
            cell_record: None,
        })
    }

    pub fn block(kind: Kind, text: &str) -> Block {
        let breaks = match kind {
            Kind::List | Kind::Table | Kind::Code => {
                text.match_indices('\n').map(|(i, _)| i + 1).collect()
            }
            _ => Vec::new(),
        };
        Block {
            kind,
            channel: Channel::Main,
            text: text.into(),
            runs: vec![Run {
                start: 0,
                end: text.len(),
                cite: cite("b-1"),
            }],
            breaks,
            columns: if kind == Kind::Table {
                text.lines()
                    .next()
                    .unwrap()
                    .split(" | ")
                    .map(String::from)
                    .collect()
            } else {
                Vec::new()
            },
            continued: false,
            flags: Vec::new(),
            origin: 0,
        }
    }

    #[test]
    fn ordinary_encoding_counts_special_tokens_as_text() {
        assert_eq!(tokens(""), 0);
        assert_eq!(tokens("hello"), 1);
        assert!(tokens("<|endoftext|>") > 1);
    }

    /// Recuentos de `cl100k_base` de `tiktoken 0.9.0` (`uv run tools/seg_tokens.py`).
    #[test]
    fn tokens_match_tiktoken() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../tests/data/tokens.json")).unwrap();
        for case in cases.as_array().unwrap() {
            let text = case["text"].as_str().unwrap();
            assert_eq!(
                tokens(text) as u64,
                case["tokens"].as_u64().unwrap(),
                "{text:?}"
            );
        }
    }

    #[test]
    fn prose_is_cut_at_the_last_fitting_space_and_keeps_every_word() {
        let text = "Canción de acentuación ñandú pingüino ".repeat(40);
        let text = text.trim_end();
        let parts = block(Kind::Prose, text).split(50);
        assert!(parts.len() > 1);
        for p in &parts {
            assert!(tokens(&p.text) <= 50 && !p.text.is_empty());
            assert!(!p.text.starts_with(' ') && !p.text.ends_with(' '));
            assert_eq!(p.runs.len(), 1);
            assert_eq!((p.runs[0].start, p.runs[0].end), (0, p.text.len()));
        }
        let joined: Vec<&str> = parts.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(joined.join(" "), text);
    }

    #[test]
    fn exact_cap_is_one_part_and_one_more_token_splits() {
        let words: Vec<String> = (0..300).map(|i| format!("w{i}")).collect();
        let mut text = String::new();
        for w in &words {
            let candidate = if text.is_empty() {
                w.clone()
            } else {
                format!("{text} {w}")
            };
            if tokens(&candidate) > 64 {
                break;
            }
            text = candidate;
        }
        let n = tokens(&text);
        assert_eq!(block(Kind::Prose, &text).split(n).len(), 1);
        assert_eq!(block(Kind::Prose, &text).split(n + 1).len(), 1);
        assert_eq!(block(Kind::Prose, &text).split(n - 1).len(), 2);
    }

    #[test]
    fn code_is_cut_by_lines_and_keeps_indentation() {
        let code: String = (0..60)
            .map(|i| format!("    fn paso_{i}() {{\n        valor({i});\n    }}\n"))
            .collect();
        let code = code.trim_end_matches('\n');
        let parts = block(Kind::Code, code).split(64);
        assert!(parts.len() > 1);
        let joined: Vec<&str> = parts.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(joined.join("\n"), code);
        assert!(parts.iter().all(|p| p.text.starts_with("    ")));
    }

    #[test]
    fn a_split_table_carries_its_header_in_columns() {
        let mut table = String::from("Fecha | Producto | Importe");
        for i in 0..80 {
            table.push_str(&format!(
                "\n2026-06-{:02} | Cacao en grano | {i}.75",
                i % 28 + 1
            ));
        }
        let parts = block(Kind::Table, &table).split(128);
        assert!(parts.len() >= 3);
        assert!(parts[0].text.starts_with("Fecha | Producto") && !parts[0].continued);
        for p in &parts[1..] {
            assert!(p.continued && !p.text.contains("Fecha | Producto"));
            assert_eq!(p.columns, ["Fecha", "Producto", "Importe"]);
        }
    }

    #[test]
    fn a_word_longer_than_the_cap_is_cut_between_characters() {
        let text = "ñ".repeat(500);
        let parts = block(Kind::Prose, &text).split(64);
        assert!(parts.len() > 1);
        assert_eq!(parts.concat_text(), text);
    }

    trait Concat {
        fn concat_text(&self) -> String;
    }
    impl Concat for Vec<Block> {
        fn concat_text(&self) -> String {
            self.iter().map(|p| p.text.as_str()).collect()
        }
    }
}
