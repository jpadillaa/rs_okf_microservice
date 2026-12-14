//! Filas y celdas de XLSX (especificación del segmentador, §5, «Filas de Excel»).
//!
//! Cada fila de datos de una región es un bloque `Row`: sus celdas con contenido, una
//! por línea, como `dirección encabezado = valor`. Cada valor tiene su cita con
//! precisión `cell`; la dirección y la etiqueta son contexto de lectura. Si la fila no
//! demuestra su dirección, la línea es `encabezado = valor` y la cita, de precisión
//! `span`.
use crate::block::{Block, Channel, Cite, Kind, Precision, Run, Span};
use anyhow::{Context, Result, bail};
use std::{collections::HashMap, sync::Arc};

/// Letra de una columna con base 1.
pub fn letters(mut col: u32) -> String {
    let mut s = Vec::new();
    while col > 0 {
        col -= 1;
        s.push(b'A' + (col % 26) as u8);
        col /= 26;
    }
    s.reverse();
    String::from_utf8(s).unwrap_or_default()
}

/// Dirección A1 en (columna, fila), con base 1.
pub fn address(a1: &str) -> Option<(u32, u32)> {
    let a1 = a1.trim().trim_start_matches('$');
    let split = a1.find(|c: char| c.is_ascii_digit())?;
    let (l, d) = a1.split_at(split);
    let l = l.trim_end_matches('$');
    if l.is_empty() || !l.bytes().all(|b| b.is_ascii_uppercase()) || l.len() > 3 {
        return None;
    }
    if d.is_empty() || !d.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let col = l
        .bytes()
        .fold(0u32, |n, b| n * 26 + u32::from(b - b'A' + 1));
    Some((col, d.parse().ok().filter(|&r| r > 0)?))
}

/// Rango `A1:G301` (o una celda) en sus esquinas.
pub fn range(r: &str) -> Option<((u32, u32), (u32, u32))> {
    match r.split_once(':') {
        Some((a, b)) => Some((address(a)?, address(b)?)),
        None => address(r).map(|a| (a, a)),
    }
}

/// Rango `range` de un localizador `xlsx_range`.
pub fn span_range(span: &Span) -> Option<((u32, u32), (u32, u32))> {
    let v: serde_json::Value = serde_json::from_str(&span.json).ok()?;
    range(v.get("range")?.as_str()?)
}

/// Celda con contenido de una fila.
pub struct Cell {
    /// Dirección A1, si la fila la demuestra.
    pub address: Option<String>,
    pub label: String,
    pub value: String,
    pub record: Option<Arc<str>>,
}

/// Bloque de una fila, o `None` si no tiene celdas con contenido.
pub fn row_block(cells: Vec<Cell>, span: &Arc<Span>, columns: &[String]) -> Option<Block> {
    let mut text = String::new();
    let mut runs = Vec::new();
    let mut breaks = Vec::new();
    for cell in cells {
        if cell.value.trim().is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
            breaks.push(text.len());
        }
        if let Some(a) = &cell.address {
            text.push_str(a);
            text.push(' ');
        }
        text.push_str(&cell.label);
        text.push_str(" = ");
        let start = text.len();
        text.push_str(&cell.value);
        let precision = if cell.address.is_some() {
            Precision::Cell
        } else {
            Precision::Span
        };
        runs.push(Run {
            start,
            end: text.len(),
            cite: Arc::new(Cite {
                span: span.clone(),
                precision,
                cell_record: cell.record.filter(|_| precision == Precision::Cell),
                cell_range: cell.address,
            }),
        });
    }
    (!runs.is_empty()).then(|| Block {
        kind: Kind::Row,
        channel: Channel::Main,
        text,
        runs,
        breaks,
        columns: columns.to_vec(),
        continued: false,
        flags: Vec::new(),
        origin: 0,
    })
}

/// Registros de un CSV RFC 4180: campos entre comillas con comas, comillas dobladas y
/// saltos de línea. Cada registro es una fila de la hoja.
pub fn csv_records(csv: &str) -> Result<Vec<Vec<String>>> {
    let csv = csv.strip_prefix('\u{feff}').unwrap_or(csv);
    let mut records = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut chars = csv.chars().peekable();
    let mut quoted = false;
    let mut started = false;
    while let Some(c) = chars.next() {
        started = true;
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => quoted = true,
            ',' => record.push(std::mem::take(&mut field)),
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' => {
                record.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut record));
                started = false;
            }
            _ => field.push(c),
        }
    }
    if quoted {
        bail!("el CSV termina dentro de un campo entre comillas");
    }
    if started {
        record.push(field);
        records.push(record);
    }
    Ok(records)
}

/// Registros JSONL por dirección de celda, como JSON compacto.
pub fn cell_records(jsonl: &str) -> Result<HashMap<String, Arc<str>>> {
    let mut out = HashMap::new();
    for (n, line) in jsonl.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line)
            .with_context(|| format!("registro de celda {} ilegible", n + 1))?;
        let cell = v
            .get("celda")
            .and_then(|c| c.as_str())
            .with_context(|| format!("registro de celda {} sin dirección", n + 1))?;
        out.insert(cell.to_owned(), Arc::from(serde_json::to_string(&v)?));
    }
    Ok(out)
}

/// Región grande leída de su CSV completo.
pub struct Region<'a> {
    pub span: &'a Arc<Span>,
    /// Fila de encabezado de la hoja, si el bundle la identifica.
    pub header_row: Option<u32>,
    /// Encabezado por letra de columna, del esquema de la región.
    pub headers: HashMap<String, String>,
    pub csv: &'a str,
    pub cells: Option<&'a str>,
}

/// Filas de datos de una región grande, en orden. La primera fila del CSV es la fila
/// superior del rango; las filas vacías conservan su posición sin producir bloque.
pub fn region_rows(region: &Region) -> Result<Vec<Block>> {
    let ((c0, r0), (c1, r1)) =
        span_range(region.span).context("la región no declara un rango A1 válido")?;
    let records = csv_records(region.csv)?;
    let height = (r1 - r0 + 1) as usize;
    if records.len() != height {
        bail!(
            "el CSV de la región tiene {} filas y su rango, {height}",
            records.len()
        );
    }
    let cells = region
        .cells
        .map(cell_records)
        .transpose()?
        .unwrap_or_default();
    let label = |col: u32| {
        let l = letters(col);
        region
            .headers
            .get(&l)
            .filter(|h| !h.trim().is_empty())
            .cloned()
            .unwrap_or(l)
    };
    let columns: Vec<String> = (c0..=c1).map(label).collect();
    let mut out = Vec::new();
    for (i, record) in records.into_iter().enumerate() {
        let row = r0 + i as u32;
        if region.header_row.is_some_and(|h| row <= h) {
            continue;
        }
        let mut row_cells = Vec::new();
        for (j, value) in record.into_iter().enumerate() {
            let col = c0 + j as u32;
            if col > c1 {
                bail!("la fila {row} del CSV tiene más campos que columnas la región");
            }
            let a = format!("{}{row}", letters(col));
            let record = cells.get(&a).cloned();
            // Una fórmula sin valor almacenado se cita como su expresión literal.
            let value = if value.is_empty() {
                record
                    .as_deref()
                    .and_then(|r| serde_json::from_str::<serde_json::Value>(r).ok())
                    .filter(|v| v.get("almacenado").is_none())
                    .and_then(|v| v.get("formula")?.as_str().map(str::to_owned))
                    .unwrap_or_default()
            } else {
                value
            };
            row_cells.push(Cell {
                address: Some(a),
                label: label(col),
                value,
                record,
            });
        }
        out.extend(row_block(row_cells, region.span, &columns));
    }
    Ok(out)
}

/// Filas de una tabla Markdown de región pequeña: la primera columna `Fila` da el número
/// real de cada fila y las demás, en orden, las columnas del rango.
pub fn table_rows(rows: &[Vec<String>], span: &Arc<Span>) -> Vec<Block> {
    let Some((head, body)) = rows.split_first() else {
        return Vec::new();
    };
    let start_col = span_range(span).map(|((c, _), _)| c);
    let numbered = head.first().is_some_and(|h| h == "Fila") && start_col.is_some();
    let skip = usize::from(numbered);
    let labels: Vec<String> = head[skip..]
        .iter()
        .enumerate()
        .map(|(j, h)| match (h.trim().is_empty(), start_col) {
            (true, Some(c)) => letters(c + j as u32),
            _ => h.clone(),
        })
        .collect();
    let mut out = Vec::new();
    for row in body {
        let number = numbered.then(|| row.first()?.parse::<u32>().ok()).flatten();
        let cells = row[skip.min(row.len())..]
            .iter()
            .enumerate()
            .map(|(j, value)| Cell {
                address: number
                    .zip(start_col)
                    .map(|(n, c)| format!("{}{n}", letters(c + j as u32))),
                label: labels.get(j).cloned().unwrap_or_default(),
                value: value.clone(),
                record: None,
            })
            .collect();
        out.extend(row_block(cells, span, &labels));
    }
    out
}

/// Filas de una lista de región pequeña: cada elemento es `A10: valor`. Los elementos de
/// una misma fila forman un bloque; uno sin dirección se cita con la región.
pub fn list_rows(items: &[String], span: &Arc<Span>) -> Vec<Block> {
    let mut out = Vec::new();
    let mut row: Vec<Cell> = Vec::new();
    let mut row_no = None;
    for item in items {
        let parsed = item
            .split_once(": ")
            .and_then(|(a, v)| address(a).map(|(c, r)| (a.trim(), c, r, v)));
        let (cell, number) = match parsed {
            Some((a, c, r, v)) => (
                Cell {
                    address: Some(a.to_owned()),
                    label: letters(c),
                    value: v.to_owned(),
                    record: None,
                },
                Some(r),
            ),
            None => (
                Cell {
                    address: None,
                    label: "Valor".into(),
                    value: item.clone(),
                    record: None,
                },
                None,
            ),
        };
        if !row.is_empty() && (number.is_none() || number != row_no) {
            out.extend(row_block(std::mem::take(&mut row), span, &[]));
        }
        row_no = number;
        row.push(cell);
    }
    out.extend(row_block(row, span, &[]));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(range: &str) -> Arc<Span> {
        Arc::new(Span {
            id: "region".into(),
            json: format!(
                r#"{{"id":"region","source_id":"original","kind":"xlsx_range","sheet":"H","range":"{range}"}}"#
            ),
            pages: None,
        })
    }

    #[test]
    fn addresses_and_letters() {
        assert_eq!(letters(1), "A");
        assert_eq!(letters(26), "Z");
        assert_eq!(letters(27), "AA");
        assert_eq!(letters(703), "AAA");
        assert_eq!(address("F250"), Some((6, 250)));
        assert_eq!(address("AA3"), Some((27, 3)));
        assert_eq!(address("Fuente"), None);
        assert_eq!(range("C5:E9"), Some(((3, 5), (5, 9))));
    }

    #[test]
    fn csv_handles_quotes_and_multiline_fields() {
        let r = csv_records("a,\"b,c\",\"d \"\"e\"\"\"\r\n,,\n\"x\ny\",z,\n").unwrap();
        assert_eq!(
            r,
            vec![
                vec!["a", "b,c", "d \"e\""],
                vec!["", "", ""],
                vec!["x\ny", "z", ""]
            ]
        );
        assert!(csv_records("\"abierto").is_err());
    }

    /// Región que empieza fuera de A1, con una fila vacía, un campo multilínea y
    /// registros JSONL en otro orden.
    #[test]
    fn region_rows_keep_their_addresses() {
        let span = span("C5:E9");
        let csv = "Nombre,Nota,Total\nAna,\"línea 1\nlínea 2\",10\n,,\nLuis,bien,\nEva,,7\n";
        let cells = r#"{"celda":"E9","almacenado":"7","formula":"=1+6","tipo":"número"}
{"celda":"E8","formula":"=SUMA(X1:X3)","tipo":"fórmula"}
{"celda":"D6","almacenado":"línea 1\nlínea 2","tipo":"texto"}
"#;
        let headers = HashMap::from([
            ("C".to_string(), "Nombre".to_string()),
            ("D".to_string(), "Nota".to_string()),
            ("E".to_string(), String::new()),
        ]);
        let rows = region_rows(&Region {
            span: &span,
            header_row: Some(5),
            headers,
            csv,
            cells: Some(cells),
        })
        .unwrap();
        let texts: Vec<&str> = rows.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "C6 Nombre = Ana\nD6 Nota = línea 1\nlínea 2\nE6 E = 10",
                "C8 Nombre = Luis\nD8 Nota = bien\nE8 E = =SUMA(X1:X3)",
                "C9 Nombre = Eva\nE9 E = 7",
            ]
        );
        let b = &rows[0];
        // Los cortes caen solo en el inicio de cada celda, no dentro del valor multilínea.
        assert_eq!(b.breaks.len(), 2);
        let run = &b.runs[1];
        assert_eq!(&b.text[run.start..run.end], "línea 1\nlínea 2");
        assert_eq!(run.cite.cell_range.as_deref(), Some("D6"));
        assert_eq!(run.cite.precision, Precision::Cell);
        assert!(run.cite.cell_record.as_deref().unwrap().contains("\"D6\""));
        let formula = &rows[1].runs[2];
        assert_eq!(formula.cite.cell_range.as_deref(), Some("E8"));
        assert!(
            rows[2].runs[1]
                .cite
                .cell_record
                .as_deref()
                .unwrap()
                .contains("=1+6")
        );
        assert_eq!(rows[0].columns, ["Nombre", "Nota", "E"]);
    }

    #[test]
    fn region_rows_reject_a_csv_of_the_wrong_height() {
        let span = span("A1:B3");
        let region = Region {
            span: &span,
            header_row: Some(1),
            headers: HashMap::new(),
            csv: "a,b\n1,2\n",
            cells: None,
        };
        assert!(region_rows(&region).is_err());
    }

    #[test]
    fn a_long_cell_keeps_its_citation_when_split() {
        let span = span("A1:A2");
        let long = "palabra ".repeat(400);
        let rows = region_rows(&Region {
            span: &span,
            header_row: Some(1),
            headers: HashMap::from([("A".to_string(), "Texto".to_string())]),
            csv: &format!("Texto\n{long}\n"),
            cells: None,
        })
        .unwrap();
        let parts = rows[0].clone().split(64);
        assert!(parts.len() > 1);
        for p in &parts {
            assert_eq!(p.runs.len(), 1);
            assert_eq!(p.runs[0].cite.cell_range.as_deref(), Some("A2"));
        }
        assert!(parts[1].continued && parts[1].columns == ["Texto"]);
    }

    #[test]
    fn small_tables_use_the_row_number_and_lists_the_address() {
        let span = span("A1:C4");
        let rows = vec![
            vec!["Fila".into(), "Parámetro".into(), "Valor".into(), "".into()],
            vec!["2".into(), "Tasa".into(), "3.5%".into(), "".into()],
            vec![
                "4".into(),
                "Rendimiento".into(),
                "#DIV/0!".into(),
                "Pendiente".into(),
            ],
        ];
        let t = table_rows(&rows, &span);
        assert_eq!(t[0].text, "A2 Parámetro = Tasa\nB2 Valor = 3.5%");
        assert_eq!(
            t[1].text,
            "A4 Parámetro = Rendimiento\nB4 Valor = #DIV/0!\nC4 C = Pendiente"
        );
        // Sin columna Fila, la cita se queda en la región.
        let plain = table_rows(&[vec!["X".into()], vec!["1".into()]], &span);
        assert_eq!(plain[0].text, "X = 1");
        assert_eq!(plain[0].runs[0].cite.precision, Precision::Span);
        let l = list_rows(
            &["A10: Fuente: sistema".into(), "A11: Ver detalle".into()],
            &span,
        );
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].text, "A10 A = Fuente: sistema");
        assert_eq!(l[0].runs[0].cite.cell_range.as_deref(), Some("A10"));
    }
}
