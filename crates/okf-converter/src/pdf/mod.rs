//! Adaptador PDF: lee cada página con pdf_oxide (caracteres, imágenes y vistas), separa
//! encabezados y pies repetidos, reconstruye el orden de lectura y los bloques con la
//! maquetación propia de `layout`, clasifica las páginas (texto digital, escaneo,
//! mixta, solo visual o en blanco), aplica OCR a los escaneos si está activo
//! (`ocr`) y divide el documento en conceptos por secciones.
mod code;
mod layout;
pub(crate) mod ocr;
mod read;

use crate::bundle::*;
use crate::format::Format;
use crate::output::*;
use crate::sections::*;
use crate::settings::Settings;
use crate::worker::{Config, Rejected};
use anyhow::{Context, Result, bail};
use layout::{Block, Item, Line, Para, Region, Run};
use pdf_oxide::PdfDocument;
use read::{Bookmark, Info, Picture, Rect};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path as FsPath,
    time::Instant,
};
use yaml_serde::Value as YamlValue;
use zip::{ZipArchive, ZipWriter};

/// Franja superior e inferior de la página donde se buscan encabezados y pies.
const FURNITURE_BAND: f32 = 0.12;
/// Cobertura a partir de la cual una imagen domina la página (escaneo o página mixta).
const LARGE_PICTURE: f32 = 0.3;
/// Mayor dimensión, en píxeles, de las vistas de página.
const VIEW_PX: f32 = 1600.0;
/// Por encima de este tamaño se acotan las cachés de texto por grupos de páginas
/// y las de imágenes por página, sin acumular las imágenes de todo el archivo.
const REOPEN_BYTES: usize = 16 * 1024 * 1024;
/// Reutiliza fuentes y objetos durante un grupo acotado de páginas, al leer el texto
/// y, después, al codificar imágenes y renderizar vistas.
const TEXT_BATCH_PAGES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Class {
    Digital,
    Mixed,
    Scanned,
    ScannedOcr,
    /// Escaneo sin capa de texto transcrito con el OCR local del servicio.
    Ocr,
    Visual,
    Blank,
}

impl Class {
    fn label(self) -> &'static str {
        match self {
            Class::Digital => "texto digital",
            Class::Mixed => "mixta (texto e imagen)",
            Class::Scanned => "escaneo sin texto",
            Class::ScannedOcr => "escaneo con capa de OCR",
            Class::Ocr => "escaneo con OCR del servicio",
            Class::Visual => "solo visual",
            Class::Blank => "en blanco",
        }
    }
    fn needs_view(self) -> bool {
        matches!(
            self,
            Class::Scanned | Class::ScannedOcr | Class::Ocr | Class::Visual
        )
    }
    /// El texto de la página no procede del PDF, sino de un OCR sin verificar.
    fn unverified(self) -> bool {
        matches!(self, Class::Scanned | Class::ScannedOcr | Class::Ocr)
    }
}

/// Resultado del OCR del servicio en una página escaneada sin capa de texto.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Ocr {
    /// Texto reconocido, con su confianza media y sus líneas de confianza baja.
    Done {
        confidence: f32,
        lines: usize,
        low_lines: usize,
    },
    /// El OCR no reconoció texto.
    Empty,
    /// No se aplicó porque se agotó el presupuesto del OCR.
    Skipped(Budget),
    /// El OCR falló; el mensaje no incluye rutas del sistema.
    Failed(String),
}

/// Presupuesto del OCR que se agotó.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Budget {
    /// Páginas transcritas por documento (`OKF_OCR_MAX_PAGES`).
    Pages,
    /// Imágenes de contenido transcritas por documento (`OKF_OCR_MAX_IMAGES`).
    Images,
    /// Tiempo y CPU: el OCR no empieza una página más tras consumir `OCR_TIME_SHARE`
    /// del plazo de la conversión o del límite de CPU del proceso (`OKF_MAX_CPU_S`).
    Time,
}

/// Resultado del OCR de una imagen de contenido (plan 4, Q1).
#[derive(Clone)]
pub(crate) enum ImageOcr {
    /// Líneas reconocidas, que se escriben debajo de la imagen.
    Done(ocr::ImageText),
    /// Sin texto reconocible: una fotografía o un dibujo.
    Empty,
    Skipped(Budget),
    Failed(String),
}

/// Lado mínimo, en píxeles, de una imagen a la que se aplica el OCR: menor, no tiene
/// líneas de texto legibles.
const OCR_MIN_IMAGE_PX: (u32, u32) = (64, 16);
/// Caracteres alfanuméricos mínimos para escribir el texto de una imagen: menos son
/// ruido del reconocimiento sobre una fotografía o un dibujo.
const OCR_MIN_IMAGE_CHARS: usize = 3;

/// Fracción del plazo de conversión (`OKF_CONVERSION_TIMEOUT_S`) que puede consumir el
/// OCR antes de dejar las páginas restantes como vista; el resto queda para ensamblar
/// y validar el bundle.
const OCR_TIME_SHARE: f64 = 2.0 / 3.0;

/// Tiempo de CPU consumido por el proceso, todos sus hilos incluidos.
fn cpu_time() -> std::time::Duration {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: getrusage solo escribe en la estructura que recibe.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) } != 0 {
        return std::time::Duration::ZERO;
    }
    let tv = |t: libc::timeval| {
        std::time::Duration::from_secs(t.tv_sec.max(0) as u64)
            + std::time::Duration::from_micros(t.tv_usec.max(0) as u64)
    };
    tv(u.ru_utime) + tv(u.ru_stime)
}

/// Página leída: líneas sin encabezados ni pies, imágenes y clasificación.
pub(crate) struct PageInfo {
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) lines: Vec<Line>,
    pub(crate) rotated: Vec<Line>,
    pub(crate) pictures: Vec<Picture>,
    pub(crate) ocr_layer: bool,
    /// Glifos OCR conservados hasta contrastar los listados con la vista.
    pub(crate) ocr_glyphs: Vec<read::Glyph>,
    pub(crate) ocr_code: Vec<(Para, Rect)>,
    /// OCR del servicio, si la página es un escaneo sin texto y el OCR está activo.
    pub(crate) ocr: Option<Ocr>,
    /// Rectángulos de las líneas de encabezado o pie de página.
    pub(crate) furniture: Vec<Rect>,
    pub(crate) class: Class,
    /// Etiqueta impresa (número de página visible).
    pub(crate) label: Option<String>,
    pub(crate) view: Option<String>,
    /// Ruta adjunta de cada imagen de contenido, por su posición en `pictures`.
    pub(crate) attached: HashMap<usize, String>,
    /// OCR de cada imagen de contenido, por su posición en `pictures` (plan 4, Q1).
    pub(crate) image_ocr: HashMap<usize, ImageOcr>,
    pub(crate) columns: bool,
}

/// Unidad del documento en orden de lectura, con sus páginas físicas (desde 1).
#[derive(Clone, Debug)]
pub(crate) struct Unit {
    pub(crate) kind: Kind,
    pub(crate) from: usize,
    pub(crate) to: usize,
    /// Caja de la unidad en cada página que ocupa (plan 3, I6).
    pub(crate) boxes: Vec<(usize, Rect)>,
}

/// Une las cajas de `more` a las de `boxes`, una por página y en orden de página.
fn union_boxes(boxes: &mut Vec<(usize, Rect)>, more: &[(usize, Rect)]) {
    for &(p, r) in more {
        match boxes.iter_mut().find(|(q, _)| *q == p) {
            Some((_, b)) => {
                b.x0 = b.x0.min(r.x0);
                b.top = b.top.min(r.top);
                b.x1 = b.x1.max(r.x1);
                b.bottom = b.bottom.max(r.bottom);
            }
            None => boxes.push((p, r)),
        }
    }
    boxes.sort_by_key(|(p, _)| *p);
}

/// Caja que encierra las líneas de un párrafo.
fn lines_box(lines: &[Line]) -> Option<Rect> {
    let rects: Vec<Rect> = lines.iter().map(Line::rect).collect();
    let first = *rects.first()?;
    Some(rects.iter().fold(first, |a, r| Rect {
        x0: a.x0.min(r.x0),
        top: a.top.min(r.top),
        x1: a.x1.max(r.x1),
        bottom: a.bottom.max(r.bottom),
    }))
}

#[derive(Clone, Debug)]
pub(crate) enum Kind {
    Para(Para),
    Table(Vec<Vec<String>>),
    Image(String),
    /// Página sin texto propio: en blanco, escaneada o solo visual.
    PageNote(usize),
    Rotated(String),
    View(usize),
    /// Texto reconocido con OCR en la imagen anterior (plan 4, Q1).
    ImageText(ocr::ImageText),
}

/// Texto repetido en encabezados o pies de página, con las páginas donde aparece.
pub(crate) struct Furniture {
    pub(crate) text: String,
    pub(crate) pages: Vec<usize>,
}

#[derive(Default)]
pub(crate) struct Tally {
    pub(crate) dehyphenated: usize,
    pub(crate) continued: Vec<(usize, usize)>,
    pub(crate) tables: Vec<usize>,
    pub(crate) images: usize,
    pub(crate) decorative: usize,
    pub(crate) broken: Vec<usize>,
    /// Páginas con imágenes que superan `OKF_MAX_IMAGE_PIXELS` y no se decodifican.
    pub(crate) oversized: Vec<usize>,
    pub(crate) rotated: Vec<usize>,
    pub(crate) views_failed: Vec<usize>,
    pub(crate) unreadable: Vec<usize>,
    pub(crate) code_continued: Vec<usize>,
    pub(crate) code_wrapped: Vec<usize>,
    pub(crate) variable_furniture: Vec<usize>,
    pub(crate) margin_headings: Vec<usize>,
    pub(crate) ocr_code: Vec<usize>,
    pub(crate) bookmark_fragments: usize,
    pub(crate) bookmark_symbols: usize,
}

pub(crate) struct Extraction {
    /// Lo que los permisos del PDF no autorizan (plan 3, I7).
    pub(crate) restrictions: Vec<String>,
    pub(crate) pages: Vec<PageInfo>,
    pub(crate) units: Vec<Unit>,
    pub(crate) furniture: Vec<Furniture>,
    pub(crate) furniture_images: Vec<(String, Vec<usize>)>,
    pub(crate) bookmarks: Vec<Bookmark>,
    pub(crate) internal_labels: Vec<String>,
    pub(crate) info: Info,
    pub(crate) tally: Tally,
    pub(crate) slide_export: bool,
    pub(crate) navigation: Vec<SideNavigation>,
}

pub(crate) struct SideNavigation {
    text: String,
    target: Option<String>,
    pages: Vec<usize>,
}

fn slide_label(title: &str) -> Option<&str> {
    let (prefix, text) = title.split_once(':').unwrap_or((title, ""));
    let parts: Vec<_> = prefix.split_whitespace().collect();
    match parts.as_slice() {
        [kind, n]
            if (kind.eq_ignore_ascii_case("Slide") || kind.eq_ignore_ascii_case("Diapositiva"))
                && n.parse::<usize>().is_ok_and(|n| n > 0) =>
        {
            Some(text.trim())
        }
        _ => None,
    }
}

fn slide_title_key(text: &str) -> String {
    norm(text).split_whitespace().collect()
}

/// Un título de diapositiva puede envolver varias líneas mientras una columna
/// lateral empieza a su lado. Se reúne por geometría antes del corte, solo si
/// reproduce el marcador y pertenece a la tipografía principal de esa página.
fn take_slide_title(
    lines: &mut Vec<Line>,
    bookmarks: &[Bookmark],
    page: usize,
) -> Option<(Para, Rect)> {
    let want = slide_title_key(slide_label(
        &bookmarks
            .iter()
            .find(|b| b.page == Some(page) && slide_label(&b.title).is_some_and(|s| !s.is_empty()))?
            .title,
    )?);
    let largest = lines
        .iter()
        .filter(|l| !l.mono && l.text().chars().filter(|c| c.is_alphabetic()).count() >= 3)
        .map(|l| l.size)
        .fold(0., f32::max);
    for i in 0..lines.len() {
        let first = &lines[i];
        if first.mono
            || first.size < 0.85 * largest
            || !want.starts_with(&slide_title_key(&first.text()))
        {
            continue;
        }
        let mut selected = vec![i];
        let mut text = first.text();
        for _ in 0..8 {
            if slide_title_key(&text) == want {
                break;
            }
            if !want.starts_with(&slide_title_key(&text)) {
                break;
            }
            let last = &lines[*selected.last()?];
            let next = lines
                .iter()
                .enumerate()
                .filter(|(_, l)| {
                    !l.mono
                        && (l.size - first.size).abs() < 0.5
                        && l.bold == first.bold
                        && (l.x0 - first.x0).abs() < 0.5 * first.size
                        && l.base > last.base + 0.5 * first.size
                        && l.base <= last.base + 1.8 * first.size
                })
                .min_by(|a, b| a.1.base.total_cmp(&b.1.base));
            let Some((j, next)) = next else {
                break;
            };
            selected.push(j);
            text.push(' ');
            text.push_str(&next.text());
        }
        if slide_title_key(&text) != want {
            continue;
        }
        let chosen: Vec<_> = selected.iter().map(|&i| lines[i].clone()).collect();
        let rect = lines_box(&chosen)?;
        let para = Para {
            size: first.size,
            bold: first.bold,
            mono: false,
            x0: first.x0,
            marker: None,
            lines: chosen,
            keep_hyphen: vec![],
            join_hyphen: vec![],
        };
        let mut index = 0;
        lines.retain(|_| {
            let keep = !selected.contains(&index);
            index += 1;
            keep
        });
        return Some((para, rect));
    }
    None
}

/// Normaliza un texto para compararlo: minúsculas, sin espacios repetidos, guiones y
/// comillas unificados.
fn norm(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{00A0}' | '\u{2007}' | '\u{202F}' | '\t' => ' ',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' => '-',
            '\u{2019}' | '\u{2018}' => '\'',
            c => c,
        })
        .filter(|c| !matches!(c, '\u{200B}' | '\u{00AD}' | '\u{FEFF}'))
        .collect::<String>()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['.', ':', ' '])
        .to_string()
}

/// Clave de un encabezado o pie: el número de la página física no cuenta, para
/// reconocer «Informe · 3» e «Informe · 4» como el mismo texto; los demás números sí
/// («5 min» y «10 min» son textos distintos).
fn furniture_key(s: &str, page: usize) -> String {
    let n = norm(s);
    if roman(&n).is_some() {
        return "#".into();
    }
    let page = page.to_string();
    let mut out = String::new();
    let mut digits = String::new();
    for c in n.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if !digits.is_empty() {
            let first = digits == page && !out.contains('#');
            out.push_str(if first { "#" } else { &digits });
            digits.clear();
        }
        out.push(c);
    }
    out.trim_end().to_string()
}

/// Texto de un encabezado o pie para documento.md: el número de la página física se
/// escribe «N», de modo que «Página 3 de 9» y «Página 4 de 9» se registran una vez.
fn furniture_text(s: &str, page: usize) -> String {
    let page = page.to_string();
    let mut out = String::new();
    let mut digits = String::new();
    let mut replaced = false;
    let text = s.split_whitespace().collect::<Vec<_>>().join(" ");
    for c in text.chars().chain(std::iter::once('\0')) {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if !digits.is_empty() {
            let first = digits == page && !replaced;
            replaced |= first;
            out.push_str(if first { "N" } else { &digits });
            digits.clear();
        }
        if c != '\0' {
            out.push(c);
        }
    }
    out
}

fn roman(s: &str) -> Option<u32> {
    let s = s.trim().to_ascii_lowercase();
    if s.is_empty() || s.len() > 8 || !s.chars().all(|c| "ivxlcdm".contains(c)) {
        return None;
    }
    let value = |c: char| match c {
        'i' => 1,
        'v' => 5,
        'x' => 10,
        'l' => 50,
        'c' => 100,
        'd' => 500,
        _ => 1000,
    };
    let v: Vec<u32> = s.chars().map(value).collect();
    let mut total = 0i64;
    for (k, &x) in v.iter().enumerate() {
        if v.get(k + 1).is_some_and(|&n| n > x) {
            total -= x as i64;
        } else {
            total += x as i64;
        }
    }
    (total > 0).then_some(total as u32)
}

/// Un encabezado de margen alineado con un número de página ya confirmado no debe
/// interrumpir la continuación de un listado. Se conserva como texto fuera del código.
fn running_header(unit: &Unit, pages: &[PageInfo]) -> bool {
    if unit.from != unit.to {
        return false;
    }
    let page = &pages[unit.from - 1];
    page.label.is_some()
        && unit.boxes.iter().any(|(_, b)| {
            b.bottom < FURNITURE_BAND * page.height
                && page
                    .furniture
                    .iter()
                    .any(|f| (f.top - b.top).abs() < 4.0 && (f.bottom - b.bottom).abs() < 4.0)
        })
}

/// Reúne la continuación de un listado y deja fuera sus notas y el encabezado de margen.
fn continue_code(
    merged: &mut [(Unit, (usize, usize))],
    u: &Unit,
    leaf: (usize, usize),
    pages: &[PageInfo],
    tally: &mut Tally,
) -> bool {
    if let Kind::Para(b) = &u.kind
        && b.mono
        && leaf.1 == layout::CODE_FLOW
        && u.boxes
            .first()
            .is_some_and(|(_, r)| r.top < 0.18 * pages[u.from - 1].height)
    {
        let mut j = merged.len();
        while j > 0
            && (merged[j - 1].1.1 == layout::CODE_NOTE || running_header(&merged[j - 1].0, pages))
        {
            j -= 1;
        }
        if j > 0 {
            let (prev, prev_leaf) = &mut merged[j - 1];
            if prev.to + 1 == u.from
                && prev_leaf.1 == layout::CODE_FLOW
                && prev
                    .boxes
                    .last()
                    .is_some_and(|(_, r)| r.bottom > 0.75 * pages[prev.to - 1].height)
                && let Kind::Para(a) = &mut prev.kind
                && a.mono
                && (a.size - b.size).abs() < 0.5
            {
                tally.code_continued.extend([prev.to, u.from]);
                a.lines.extend(b.lines.iter().cloned());
                prev.to = u.to;
                union_boxes(&mut prev.boxes, &u.boxes);
                return true;
            }
        }
    }
    false
}

/// Número de página impreso en una línea: «12», «xii», «- 12 -», «Página 12 de 40»,
/// «Page 4 of 9» o «4 / 9», también al final de un encabezado. Devuelve la etiqueta
/// literal y el total si lo indica.
fn printed_number(text: &str) -> Option<(String, Option<usize>)> {
    let t = text.trim();
    let words: Vec<&str> = t.split_whitespace().collect();
    let digits = |w: &str| w.len() <= 5 && !w.is_empty() && w.chars().all(|c| c.is_ascii_digit());
    match words.as_slice() {
        [w] if digits(w) || roman(w).is_some() => return Some((w.to_string(), None)),
        ["-" | "–" | "—", w, "-" | "–" | "—"] if digits(w) => {
            return Some((w.to_string(), None));
        }
        [a, "/" | "of" | "de", b] if digits(a) && digits(b) => {
            return Some((a.to_string(), b.parse().ok()));
        }
        _ => {}
    }
    // «… Página 12 de 40» o «… Page 12».
    let n = words.len();
    for k in (0..n).rev().take(4) {
        let w = words[k].to_lowercase();
        if matches!(
            w.as_str(),
            "page" | "página" | "pagina" | "pág." | "pág" | "p."
        ) && let Some(num) = words.get(k + 1).filter(|w| digits(w))
        {
            let total = match words.get(k + 2..k + 4) {
                Some([sep, tot]) if matches!(*sep, "of" | "de" | "/") && digits(tot) => {
                    tot.parse().ok()
                }
                _ => None,
            };
            let consumed = k + 2 + if total.is_some() { 2 } else { 0 };
            if consumed == n {
                return Some((num.to_string(), total));
            }
        }
    }
    None
}

/// Cabeceras variables: misma línea base que un folio confirmado y un puesto
/// tipográfico que reaparece en tres páginas. No depende del texto del capítulo.
fn variable_furniture(
    pages: &[PageInfo],
    numbered: &HashSet<(usize, usize)>,
) -> HashSet<(usize, usize)> {
    let mut slots: HashMap<_, HashSet<usize>> = HashMap::new();
    let mut candidates = Vec::new();
    for (p, page) in pages.iter().enumerate() {
        for (i, line) in page.lines.iter().enumerate() {
            if numbered.contains(&(p, i)) || line.mono {
                continue;
            }
            let top = line.bottom() < FURNITURE_BAND * page.height;
            let bottom = line.top() > (1.0 - FURNITURE_BAND) * page.height;
            if !(top || bottom)
                || !page.lines.iter().enumerate().any(|(j, folio)| {
                    numbered.contains(&(p, j))
                        && (line.base - folio.base).abs() <= 0.5 * line.size.min(folio.size)
                        && (folio.size * 2.0 / 3.0..=1.25 * folio.size).contains(&line.size)
                        && (line.x1 <= folio.x0 || line.x0 >= folio.x1)
                })
            {
                continue;
            }
            let slot = (
                top,
                (line.base / page.height * 1000.0).round() as i32,
                (line.size * 2.0).round() as i32,
                line.bold,
            );
            slots.entry(slot).or_default().insert(p);
            candidates.push((p, i, slot));
        }
    }
    candidates
        .into_iter()
        .filter(|(_, _, slot)| slots[slot].len() >= 3)
        .map(|(p, i, _)| (p, i))
        .collect()
}

/// Reúne el número lateral con la primera línea del título antes de cortar por
/// columnas. Exige el marcador completo, su página y la alineación del original.
fn heading_number(prefix: &str) -> bool {
    let mut parts = prefix.split('.');
    let first = parts.next().unwrap_or_default();
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let rest: Vec<_> = parts.collect();
    (digits(first)
        || (first.len() == 1 && first.chars().all(|c| c.is_ascii_alphabetic()) && !rest.is_empty()))
        && rest.iter().all(|part| digits(part))
}

fn join_margin_headings(lines: &mut Vec<Line>, bookmarks: &[Bookmark], page: usize) -> usize {
    let mut joined = 0;
    for bookmark in bookmarks.iter().filter(|b| b.page == Some(page)) {
        let want = norm(&bookmark.title);
        let Some((prefix, _)) = want.split_once(' ') else {
            continue;
        };
        if !heading_number(prefix) {
            continue;
        }
        let Some(i) = lines
            .iter()
            .position(|l| !l.mono && norm(&l.text()) == prefix)
        else {
            continue;
        };
        let number = &lines[i];
        let mut right: Vec<_> = lines
            .iter()
            .enumerate()
            .filter(|(j, l)| {
                *j != i
                    && !l.mono
                    && l.bold == number.bold
                    && (l.size - number.size).abs() <= 0.5
                    && (l.base - number.base).abs() <= 0.3 * number.size
                    && l.x0 >= number.x1
                    && l.x0 - number.x1 <= 6.0 * number.size
            })
            .map(|(j, _)| j)
            .collect();
        right.sort_by(|&a, &b| lines[a].x0.total_cmp(&lines[b].x0));
        let Some(&j) = right.first() else { continue };
        // El resto de un título de varias líneas debe reproducir el marcador,
        // sin saltar prosa ni cambiar de columna o de formato.
        let mut text = format!("{} {}", number.text(), lines[j].text());
        let mut last = &lines[j];
        for _ in 0..3 {
            if norm(&text) == want || !want.starts_with(&norm(&text)) {
                break;
            }
            let next = lines
                .iter()
                .filter(|l| {
                    !l.mono
                        && l.bold == last.bold
                        && (l.size - last.size).abs() <= 0.5
                        && (l.x0 - lines[j].x0).abs() <= 0.5 * last.size
                        && l.base > last.base + 0.5 * last.size
                        && l.base <= last.base + 1.8 * last.size
                })
                .min_by(|a, b| a.base.total_cmp(&b.base));
            let Some(next) = next else { break };
            text.push(' ');
            text.push_str(&next.text());
            last = next;
        }
        if norm(&text) != want {
            continue;
        }
        let mut heading = lines[j].clone();
        let mut runs = lines[i].runs.clone();
        runs.push(Run {
            text: " ".into(),
            bold: heading.bold,
            italic: false,
            link: None,
        });
        runs.extend(heading.runs);
        heading.runs = runs;
        heading.x0 = lines[i].x0;
        lines[j] = heading;
        lines.remove(i);
        joined += 1;
    }
    joined
}

/// Lee páginas, adjunta imágenes y devuelve unidades en orden de lectura.
/// Imágenes y vista que se preparan para una página.
struct Plan {
    p: usize,
    /// Imágenes que la página adjunta: posición en `pictures`, en la enumeración de
    /// pdf_oxide y huella.
    wanted: Vec<(usize, usize, String)>,
    /// Imágenes de `wanted` aún no escritas, por su posición en pdf_oxide.
    missing: Vec<usize>,
    view: bool,
    /// Recuperar listados de la capa OCR con los píxeles de la vista.
    raster: bool,
    /// Imágenes de contenido a las que se aplica el OCR: posición en `pictures`, en la
    /// enumeración de pdf_oxide y huella; y las que se omiten por el presupuesto.
    ocr: Vec<(usize, usize, String)>,
    ocr_skipped: Vec<(usize, Budget)>,
}

/// OCR de la imagen `index` (en la enumeración de pdf_oxide) de la página `p`: sin
/// texto si es demasiado pequeña o lo reconocido es ruido.
fn image_ocr(
    engine: &std::result::Result<&ocr::Engine, String>,
    d: &PdfDocument,
    p: usize,
    index: usize,
    cfg: &Config,
) -> ImageOcr {
    let engine = match engine {
        Ok(e) => e,
        Err(e) => return ImageOcr::Failed(e.clone()),
    };
    let Some(pixels) = read::picture_pixels(d, p, index, cfg.max_image_pixels) else {
        return ImageOcr::Failed("no se pudo leer la imagen".into());
    };
    if pixels.width() < OCR_MIN_IMAGE_PX.0 || pixels.height() < OCR_MIN_IMAGE_PX.1 {
        return ImageOcr::Empty;
    }
    match ocr::image(engine, &pixels) {
        Ok(t) => {
            let chars: usize = t
                .lines
                .iter()
                .map(|l| l.chars().filter(|c| c.is_alphanumeric()).count())
                .sum();
            if chars < OCR_MIN_IMAGE_CHARS {
                ImageOcr::Empty
            } else {
                ImageOcr::Done(t)
            }
        }
        Err(e) => ImageOcr::Failed(e.to_string()),
    }
}

/// `f` aplicado a cada página de `pages`, por tramos de `TEXT_BATCH_PAGES`, con hasta
/// `threads` hilos y los resultados en orden. pdf_oxide no admite el uso simultáneo de un
/// documento (decodifica mal imágenes y texto), así que cada tramo abre el suyo; con un
/// solo hilo se usa `shared`, si está abierto, como antes de admitir varios hilos.
fn by_chunks<R: Send>(
    bytes: &[u8],
    shared: Option<&PdfDocument>,
    pages: std::ops::Range<usize>,
    threads: usize,
    f: impl Fn(&PdfDocument, usize) -> R + Sync,
) -> Result<Vec<R>> {
    let chunks: Vec<std::ops::Range<usize>> = pages
        .clone()
        .step_by(TEXT_BATCH_PAGES)
        .map(|a| a..pages.end.min(a + TEXT_BATCH_PAGES))
        .collect();
    let done = parallel_map(&chunks, threads, |chunk| -> Result<Vec<R>> {
        let own;
        let d = match shared {
            Some(d) if threads == 1 => d,
            _ => {
                own = read::open(bytes)?;
                &own
            }
        };
        Ok(chunk.clone().map(|p| f(d, p)).collect())
    });
    let mut out = Vec::with_capacity(pages.len());
    for chunk in done {
        out.extend(chunk?);
    }
    Ok(out)
}

/// `f` aplicado a cada elemento, con hasta `threads` hilos, y los resultados en el orden
/// de `items`. Con un hilo, o un solo elemento, no se crea ninguno.
fn parallel_map<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let threads = threads.min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done: Vec<(usize, R)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(item) = items.get(i) else {
                            break out;
                        };
                        out.push((i, f(item)));
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    });
    let mut slots: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    for (i, r) in done {
        slots[i] = Some(r);
    }
    slots
        .into_iter()
        .map(|r| r.expect("resultado de cada elemento"))
        .collect()
}

pub(crate) fn extract(
    bytes: &[u8],
    cfg: &Config,
    z: &mut ZipWriter<fs::File>,
) -> Result<Extraction> {
    let started = Instant::now();
    // CPU de esta conversión: el proceso del servicio solo hace una, pero las pruebas
    // comparten el suyo.
    let cpu_started = cpu_time();
    let max_pages = cfg.max_pages;
    let reopen = bytes.len() > REOPEN_BYTES;
    let first = read::open(bytes)?;
    let n = read::page_count(&first)?;
    if n == 0 {
        return Err(Rejected("el PDF no tiene páginas".into()).into());
    }
    if n > max_pages {
        return Err(Rejected(format!(
            "el PDF tiene {n} páginas y el límite es {max_pages} (OKF_MAX_PAGES)"
        ))
        .into());
    }
    let info = read::info(&first);
    let restrictions = read::restrictions(&first);
    let bookmarks = read::bookmarks(&first);
    let uri_aliases = read::uri_aliases(&first, n);
    let slide_pages: HashSet<_> = bookmarks
        .iter()
        .filter(|b| slide_label(&b.title).is_some())
        .filter_map(|b| b.page)
        .filter(|&p| p < n)
        .collect();
    let slide_export = slide_pages.len() >= 2
        && slide_pages.len() * 5 >= n * 4
        && (0..n)
            .filter(|&p| {
                let (x0, y0, x1, y1) = read::media_box(&first, p);
                x1 - x0 > y1 - y0
            })
            .count()
            * 5
            >= n * 4;
    let internal_labels = read::internal_labels(&first, n);
    // Los recursos de un documento grande se reabren por página; no se guarda el primero.
    let doc = (!reopen).then_some(first);
    let with_doc = |f: &mut dyn FnMut(&PdfDocument) -> Result<()>| -> Result<()> {
        match &doc {
            Some(d) => f(d),
            None => f(&read::open(bytes)?),
        }
    };
    let mut tally = Tally::default();
    // 1. Líneas e imágenes de cada página. Con varios hilos (`OKF_CONVERSION_THREADS`)
    //    se leen a la vez tantos tramos de páginas como hilos y se incorporan en orden.
    let mut pages: Vec<PageInfo> = Vec::with_capacity(n);
    let mut hints = Vec::with_capacity(n);
    let window = cfg.threads * TEXT_BATCH_PAGES;
    for first in (0..n).step_by(window) {
        let group: Vec<usize> = (first..n.min(first + window)).collect();
        let read = by_chunks(
            bytes,
            doc.as_ref(),
            first..n.min(first + window),
            cfg.threads,
            |d, p| -> Result<_> {
                let raw = read::page_with_aliases(d, p, &uri_aliases)?;
                let hint = if slide_export {
                    (
                        read::rulings(d, p),
                        read::small_controls(d, p),
                        read::lateral_links(d, p),
                    )
                } else {
                    (Vec::new(), Vec::new(), Vec::new())
                };
                let (lines, rotated) = layout::lines(&raw.glyphs);
                Ok((raw, hint, lines, rotated))
            },
        )?;
        for (&p, result) in group.iter().zip(read) {
            let (raw, hint, lines, rotated) = result?;
            hints.push(hint);
            if raw.glyphs.iter().any(|g| g.c == '\u{FFFD}') {
                tally.unreadable.push(p + 1);
            }
            if !rotated.is_empty() {
                tally.rotated.push(p + 1);
            }
            tally.decorative += raw.pictures.iter().filter(|x| x.hash.is_none()).count();
            pages.push(PageInfo {
                width: raw.width,
                height: raw.height,
                lines,
                rotated,
                pictures: raw.pictures,
                ocr_layer: raw.ocr_layer,
                ocr_glyphs: if raw.ocr_layer {
                    raw.glyphs
                } else {
                    Vec::new()
                },
                ocr_code: Vec::new(),
                ocr: None,
                furniture: Vec::new(),
                class: Class::Digital,
                label: None,
                view: None,
                attached: HashMap::new(),
                image_ocr: HashMap::new(),
                columns: false,
            });
        }
    }
    let mut navigation: Vec<SideNavigation> = Vec::new();
    if slide_export {
        let mut slots: Vec<(Rect, HashSet<usize>)> = Vec::new();
        for (p, (_, _, links)) in hints.iter().enumerate() {
            for link in links {
                if let Some((_, seen)) = slots.iter_mut().find(|(r, _)| {
                    (r.x0 - link.rect.x0).abs() < 2.
                        && (r.top - link.rect.top).abs() < 2.
                        && (r.bottom - link.rect.bottom).abs() < 2.
                }) {
                    seen.insert(p);
                } else {
                    slots.push((link.rect, HashSet::from([p])));
                }
            }
        }
        slots.retain(|(_, seen)| seen.len() >= 2);
        let full = slots.clone();
        slots.retain(|(r, _)| {
            !full.iter().any(|(outer, _)| {
                outer.area() > r.area() + 1.
                    && outer.x0 <= r.x0 + 2.
                    && outer.x1 >= r.x1 - 2.
                    && outer.top <= r.top + 2.
                    && outer.bottom >= r.bottom - 2.
            })
        });
        slots.sort_by(|a, b| a.0.top.total_cmp(&b.0.top));
        for (p, page) in pages.iter_mut().enumerate() {
            for (rect, _) in &slots {
                let mut text = String::new();
                with_doc(&mut |d| {
                    text = read::sidebar_text(d, p, *rect);
                    Ok(())
                })?;
                if text.is_empty() {
                    continue;
                }
                let target = hints[p]
                    .2
                    .iter()
                    .find(|l| {
                        (l.rect.x0 - rect.x0).abs() < 2. && (l.rect.top - rect.top).abs() < 2.
                    })
                    .map(|l| l.target.clone());
                if let Some(nav) = navigation
                    .iter_mut()
                    .find(|nav| nav.text == text && nav.target == target)
                {
                    if nav.pages.last() != Some(&(p + 1)) {
                        nav.pages.push(p + 1);
                    }
                } else {
                    navigation.push(SideNavigation {
                        text,
                        target,
                        pages: vec![p + 1],
                    });
                }
                let marginal = |l: &Line| {
                    l.x0 >= rect.x0 - 2.
                        && l.x0 <= rect.x1 + 2.
                        && l.base >= rect.top - 4.
                        && l.base <= rect.bottom + 4.
                };
                page.lines.retain(|l| !marginal(l));
                page.rotated.retain(|l| !marginal(l));
            }
        }
    }
    // 2. Imágenes repetidas en muchas páginas (logotipos, fondos de plantilla): se
    //    registran una vez en documento.md.
    let mut by_hash: HashMap<String, Vec<usize>> = HashMap::new();
    for (p, page) in pages.iter().enumerate() {
        let mut seen = HashSet::new();
        for pic in &page.pictures {
            if let Some(h) = &pic.hash
                && seen.insert(h.clone())
            {
                by_hash.entry(h.clone()).or_default().push(p);
            }
        }
    }
    let template = |h: &str| {
        by_hash
            .get(h)
            .is_some_and(|v| v.len() >= 2 && (v.len() >= 3 || v.len() * 2 >= n))
    };
    // Imagen de contenido mayor de la página, sin contar las de plantilla.
    let largest = |page: &PageInfo| {
        page.pictures
            .iter()
            .filter(|x| x.hash.as_deref().is_some_and(|h| !template(h)))
            .map(|x| x.coverage)
            .fold(0.0f32, f32::max)
    };
    let text_chars = |page: &PageInfo| -> usize {
        page.lines
            .iter()
            .chain(&page.rotated)
            .map(|l| l.text().chars().filter(|c| !c.is_whitespace()).count())
            .sum()
    };
    // 3. OCR de los escaneos sin capa de texto, antes de buscar encabezados y pies para
    //    que también se separen los de las páginas escaneadas.
    // Modelos del OCR, cargados al llegar al primer escaneo o a la primera imagen.
    let mut engine: Option<std::result::Result<ocr::Engine, String>> = None;
    if cfg.ocr.enabled {
        let budget = cfg.timeout.mul_f64(OCR_TIME_SHARE);
        let mut queue: Vec<usize> = Vec::new();
        for (p, page) in pages.iter_mut().enumerate() {
            if text_chars(page) > 0 || largest(page) < LARGE_PICTURE {
                continue;
            }
            if queue.len() >= cfg.ocr.max_pages {
                page.ocr = Some(Ocr::Skipped(Budget::Pages));
            } else {
                queue.push(p);
            }
        }
        // Se reconocen a la vez tantas páginas como hilos (`OKF_CONVERSION_THREADS`), cada
        // una con su propio documento salvo con un hilo; el presupuesto de tiempo se
        // comprueba antes de cada grupo, que con un hilo es una página.
        for group in queue.chunks(cfg.threads) {
            if started.elapsed() >= budget
                || cpu_time().saturating_sub(cpu_started) >= cfg.cpu_limit().mul_f64(OCR_TIME_SHARE)
            {
                for &p in group {
                    pages[p].ocr = Some(Ocr::Skipped(Budget::Time));
                }
                continue;
            }
            let loaded = engine.get_or_insert_with(|| {
                ocr::Engine::load(&cfg.ocr.models_dir, cfg.ocr.model).map_err(|e| e.to_string())
            });
            let loaded = match loaded {
                Ok(engine) => &*engine,
                Err(e) => {
                    for &p in group {
                        pages[p].ocr = Some(Ocr::Failed(e.clone()));
                    }
                    continue;
                }
            };
            let texts = parallel_map(group, cfg.threads, |&p| -> Result<ocr::PageText> {
                let own;
                let d = match &doc {
                    Some(d) if cfg.threads == 1 => d,
                    _ => {
                        own = read::open(bytes)?;
                        &own
                    }
                };
                ocr::page(loaded, d, p)
            });
            for (&p, text) in group.iter().zip(texts) {
                let page = &mut pages[p];
                page.ocr = Some(match text {
                    Ok(t) if t.lines == 0 => Ocr::Empty,
                    Ok(t) => {
                        let (lines, rotated) = layout::lines(&t.glyphs);
                        page.lines = lines;
                        page.rotated = rotated;
                        Ocr::Done {
                            confidence: t.confidence,
                            lines: t.lines,
                            low_lines: t.low_lines,
                        }
                    }
                    Err(e) => Ocr::Failed(e.to_string()),
                });
            }
        }
    }
    // 4. Encabezados y pies de página: textos de las franjas superior e inferior que se
    //    repiten, y números de página impresos.
    let mut keys: HashMap<(bool, String), Vec<usize>> = HashMap::new();
    for (p, page) in pages.iter().enumerate() {
        let mut seen = HashSet::new();
        for line in &page.lines {
            let top = line.bottom() < FURNITURE_BAND * page.height;
            let bottom = line.top() > (1.0 - FURNITURE_BAND) * page.height;
            if !(top || bottom) {
                continue;
            }
            // Dos claves: el texto literal y el texto sin el número de la página.
            for key in [norm(&line.text()), furniture_key(&line.text(), p + 1)] {
                if seen.insert((top, key.clone())) {
                    keys.entry((top, key)).or_default().push(p);
                }
            }
        }
    }
    let threshold = 2.max((n as f32 * 0.3).ceil() as usize);
    let repeated = |top: bool, text: &str, page: usize| {
        n >= 2
            && [norm(text), furniture_key(text, page)].iter().any(|k| {
                keys.get(&(top, k.clone()))
                    .is_some_and(|v| v.len() >= threshold)
            })
    };
    // Números impresos: se aceptan los que mantienen la misma diferencia con la página
    // física en al menos dos páginas, o los que declaran el total de páginas.
    let mut candidates: Vec<(usize, usize, String, i64)> = Vec::new();
    for (p, page) in pages.iter().enumerate() {
        for (i, line) in page.lines.iter().enumerate() {
            let in_band = line.bottom() < FURNITURE_BAND * page.height
                || line.top() > (1.0 - FURNITURE_BAND) * page.height;
            if !in_band || n < 2 {
                continue;
            }
            if let Some((label, total)) = printed_number(&line.text()) {
                let value = label
                    .parse::<i64>()
                    .ok()
                    .or_else(|| roman(&label).map(i64::from));
                let Some(value) = value else { continue };
                let offset = if total == Some(n) {
                    i64::MIN
                } else {
                    value - (p as i64 + 1) + if roman(&label).is_some() { 1 << 32 } else { 0 }
                };
                candidates.push((p, i, label, offset));
            }
        }
    }
    let mut offsets: HashMap<i64, HashSet<usize>> = HashMap::new();
    for (p, _, _, o) in &candidates {
        offsets.entry(*o).or_default().insert(*p);
    }
    let mut numbered: HashSet<(usize, usize)> = HashSet::new();
    for (p, i, label, o) in &candidates {
        if *o == i64::MIN || offsets[o].len() >= 2 {
            numbered.insert((*p, *i));
            if pages[*p].label.is_none() {
                pages[*p].label = Some(label.clone());
            }
        }
    }
    let variable = variable_furniture(&pages, &numbered);
    let mut furniture: Vec<Furniture> = Vec::new();
    for (p, page) in pages.iter_mut().enumerate() {
        let height = page.height;
        let mut kept = Vec::with_capacity(page.lines.len());
        // Cada fila de cabecera variable se registra entera, sin su folio y sin
        // fragmentar la numeración del título que forma parte de ella.
        let mut marginal: Vec<_> = page
            .lines
            .iter()
            .enumerate()
            .filter(|(i, _)| variable.contains(&(p, *i)))
            .map(|(_, line)| line.clone())
            .collect();
        marginal.sort_by(|a, b| a.base.total_cmp(&b.base).then(a.x0.total_cmp(&b.x0)));
        let mut rows: Vec<Vec<Line>> = Vec::new();
        for line in marginal {
            if let Some(row) = rows.last_mut()
                && (row[0].base - line.base).abs() < 0.5 * line.size
            {
                row.push(line);
            } else {
                rows.push(vec![line]);
            }
        }
        for mut row in rows {
            row.sort_by(|a, b| a.x0.total_cmp(&b.x0));
            let shown = row.iter().map(Line::text).collect::<Vec<_>>().join(" ");
            match furniture.iter_mut().find(|f| f.text == shown) {
                Some(f) => {
                    if f.pages.last() != Some(&(p + 1)) {
                        f.pages.push(p + 1);
                    }
                }
                None => furniture.push(Furniture {
                    text: shown,
                    pages: vec![p + 1],
                }),
            }
            tally.variable_furniture.push(p + 1);
        }
        for (i, line) in std::mem::take(&mut page.lines).into_iter().enumerate() {
            if variable.contains(&(p, i)) {
                page.furniture.push(line.rect());
                continue;
            }
            let top = line.bottom() < FURNITURE_BAND * height;
            let bottom = line.top() > (1.0 - FURNITURE_BAND) * height;
            let text = line.text();
            if numbered.contains(&(p, i)) || ((top || bottom) && repeated(top, &text, p + 1)) {
                page.furniture.push(line.rect());
                // El texto literal si se repite tal cual; si no, sin el número de página.
                let literal = keys
                    .get(&(top, norm(&text)))
                    .is_some_and(|v| v.len() >= threshold);
                let shown = if literal {
                    text.split_whitespace().collect::<Vec<_>>().join(" ")
                } else {
                    furniture_text(&text, p + 1)
                };
                // Un número de página suelto queda en `page_labels`, no en la lista.
                if !numbered.contains(&(p, i)) || text.chars().any(char::is_alphabetic) {
                    match furniture.iter_mut().find(|f| f.text == shown) {
                        Some(f) => {
                            if f.pages.last() != Some(&(p + 1)) {
                                f.pages.push(p + 1);
                            }
                        }
                        None => furniture.push(Furniture {
                            text: shown,
                            pages: vec![p + 1],
                        }),
                    }
                }
            } else {
                kept.push(line);
            }
        }
        page.lines = kept;
        if join_margin_headings(&mut page.lines, &bookmarks, p) > 0 {
            tally.margin_headings.push(p + 1);
        }
    }
    tally.variable_furniture.dedup();
    // 5. Clasificación de cada página.
    for (p, page) in pages.iter_mut().enumerate() {
        let large = largest(page);
        let class = if matches!(page.ocr, Some(Ocr::Done { .. })) {
            Class::Ocr
        } else if text_chars(page) == 0 {
            if large >= LARGE_PICTURE {
                Class::Scanned
            } else {
                let mut ignore = page.furniture.clone();
                ignore.extend(
                    page.pictures
                        .iter()
                        .filter(|x| x.hash.is_none())
                        .map(|x| x.rect),
                );
                let mut blank = true;
                with_doc(&mut |d| {
                    blank = read::looks_blank(d, p, &ignore).unwrap_or(false);
                    Ok(())
                })?;
                if blank && large == 0.0 {
                    Class::Blank
                } else {
                    Class::Visual
                }
            }
        } else if page.ocr_layer && large >= LARGE_PICTURE {
            Class::ScannedOcr
        } else if large >= LARGE_PICTURE {
            Class::Mixed
        } else {
            Class::Digital
        };
        page.class = class;
    }
    // 6. Imágenes adjuntas y vistas de las páginas que no se pueden transcribir.
    let mut written: HashMap<String, String> = HashMap::new();
    let mut furniture_images: Vec<(String, Vec<usize>)> = Vec::new();
    // Se preparan a la vez tantos tramos de páginas como hilos (`OKF_CONVERSION_THREADS`)
    // y después se escriben en orden, de modo que el bundle no depende de los hilos.
    let window = cfg.threads * TEXT_BATCH_PAGES;
    let mut first = 0;
    // OCR de las imágenes de contenido: resultado por huella (una imagen repetida se
    // reconoce una vez) e imágenes planificadas, para el presupuesto.
    let mut image_results: HashMap<String, ImageOcr> = HashMap::new();
    let mut images_planned = 0;
    while first < n {
        let end = n.min(first + window);
        let out_of_time = started.elapsed() >= cfg.timeout.mul_f64(OCR_TIME_SHARE)
            || cpu_time().saturating_sub(cpu_started) >= cfg.cpu_limit().mul_f64(OCR_TIME_SHARE);
        let mut planned_now: HashSet<String> = HashSet::new();
        // Imágenes que cada página adjunta y las que aún no se han escrito. Dos páginas
        // del tramo que comparten una imagen nueva la preparan las dos, y la segunda
        // usa la escrita por la primera, como al prepararlas una a una.
        let plans: Vec<Plan> = (first..end)
            .map(|p| {
                let page = &pages[p];
                let wanted: Vec<(usize, usize, String)> = page
                    .pictures
                    .iter()
                    .enumerate()
                    .filter_map(|(k, x)| x.hash.clone().map(|h| (k, x.index, h)))
                    .filter(|(_, _, h)| template(h) || !page.class.needs_view())
                    .collect();
                let missing: Vec<usize> = wanted
                    .iter()
                    .filter(|(_, _, h)| !written.contains_key(h))
                    .map(|(_, i, _)| *i)
                    .collect();
                // OCR de las imágenes de contenido: las adjuntas que no son de plantilla.
                let (mut ocr_now, mut ocr_skipped) = (Vec::new(), Vec::new());
                if cfg.ocr.enabled && !page.class.needs_view() {
                    for (k, index, h) in wanted.iter().filter(|(_, _, h)| !template(h)) {
                        if image_results.contains_key(h) || planned_now.contains(h) {
                            continue;
                        }
                        if images_planned >= cfg.ocr.max_images {
                            ocr_skipped.push((*k, Budget::Images));
                        } else if out_of_time {
                            ocr_skipped.push((*k, Budget::Time));
                        } else {
                            images_planned += 1;
                            planned_now.insert(h.clone());
                            ocr_now.push((*k, *index, h.clone()));
                        }
                    }
                }
                Plan {
                    p,
                    wanted,
                    missing,
                    view: page.class.needs_view() || slide_export,
                    raster: page.class == Class::ScannedOcr && !page.ocr_glyphs.is_empty(),
                    ocr: ocr_now,
                    ocr_skipped,
                }
            })
            .collect();
        if plans.iter().any(|x| !x.ocr.is_empty()) && engine.is_none() {
            engine = Some(
                ocr::Engine::load(&cfg.ocr.models_dir, cfg.ocr.model).map_err(|e| e.to_string()),
            );
        }
        let ocr_engine = match &engine {
            Some(Ok(e)) => Ok(e),
            Some(Err(e)) => Err(e.clone()),
            None => Err(String::new()),
        };
        // Una página sin recursos nuevos, vista ni OCR no necesita el documento: un tramo
        // sin ninguna no lo abre.
        let prepared = if plans
            .iter()
            .any(|x| !x.missing.is_empty() || x.view || !x.ocr.is_empty())
        {
            by_chunks(bytes, doc.as_ref(), first..end, cfg.threads, |d, p| {
                let plan = &plans[p - first];
                let page = &pages[p];
                let texts: Vec<(usize, String, ImageOcr)> = plan
                    .ocr
                    .iter()
                    .map(|(k, index, h)| (*k, h.clone(), image_ocr(&ocr_engine, d, p, *index, cfg)))
                    .collect();
                let encoded = if plan.missing.is_empty() {
                    Vec::new()
                } else {
                    read::encoded(d, p, &plan.missing, cfg.max_image_pixels)
                };
                // Los listados de la capa OCR se recuperan aquí, con los píxeles de la
                // vista, para no conservarlos hasta escribirla.
                let view = plan.view.then(|| {
                    read::render_view(d, p, VIEW_PX).and_then(|r| {
                        let recovered = plan.raster.then(|| {
                            let mut lines = page.lines.clone();
                            let code = code::recover(
                                &mut lines,
                                &page.ocr_glyphs,
                                &r.rgb(),
                                page.width,
                                page.height,
                            );
                            (lines, code)
                        });
                        Ok((r.png()?, recovered))
                    })
                });
                (encoded, view, texts)
            })?
        } else {
            plans
                .iter()
                .map(|_| (Vec::new(), None, Vec::new()))
                .collect()
        };
        for (plan, (encoded, view, texts)) in plans.into_iter().zip(prepared) {
            let p = plan.p;
            let page = &mut pages[p];
            for (k, h, result) in texts {
                image_results.insert(h, result.clone());
                page.image_ocr.insert(k, result);
            }
            for (k, budget) in plan.ocr_skipped {
                page.image_ocr.insert(k, ImageOcr::Skipped(budget));
            }
            // Una imagen repetida toma el resultado de su primera aparición.
            for (k, _, h) in &plan.wanted {
                if !page.image_ocr.contains_key(k)
                    && !template(h)
                    && let Some(result) = image_results.get(h)
                {
                    page.image_ocr.insert(*k, result.clone());
                }
            }
            let mut encoded = plan.missing.iter().zip(encoded);
            let mut ordinal = 0;
            for (k, index, hash) in plan.wanted {
                let path = match written.get(&hash) {
                    Some(path) => path.clone(),
                    None => {
                        let Some((_, e)) = encoded.find(|(i, _)| **i == index) else {
                            continue;
                        };
                        let e = match e {
                            read::Encoding::Ready(e) => e,
                            read::Encoding::TooLarge => {
                                tally.oversized.push(p + 1);
                                continue;
                            }
                            read::Encoding::Failed => {
                                tally.broken.push(p + 1);
                                continue;
                            }
                        };
                        ordinal += 1;
                        let path =
                            format!("assets/pagina-{:03}-imagen-{ordinal:02}.{}", p + 1, e.ext);
                        write_zip_file(z, &path, &e.bytes)?;
                        written.insert(hash.clone(), path.clone());
                        path
                    }
                };
                if template(&hash) {
                    match furniture_images.iter_mut().find(|(x, _)| *x == path) {
                        Some((_, v)) => v.push(p + 1),
                        None => furniture_images.push((path, vec![p + 1])),
                    }
                } else {
                    page.attached.insert(k, path);
                }
            }
            match view {
                Some(Ok((png, recovered))) => {
                    if let Some((lines, code)) = recovered {
                        page.lines = lines;
                        page.ocr_code = code;
                        tally
                            .ocr_code
                            .extend(std::iter::repeat_n(p + 1, page.ocr_code.len()));
                    }
                    let path = format!("assets/pagina-{:03}.png", p + 1);
                    write_zip_file(z, &path, &png)?;
                    page.view = Some(path);
                }
                Some(Err(_)) => tally.views_failed.push(p + 1),
                None => {}
            }
            drop(std::mem::take(&mut page.ocr_glyphs));
        }
        first = end;
    }
    tally.broken.dedup();
    tally.oversized.dedup();
    // 7. Orden de lectura y bloques de cada página.
    let mut units: Vec<Unit> = Vec::new();
    let mut leaves_of: Vec<(usize, usize)> = Vec::new();
    for (p, page) in pages.iter_mut().enumerate() {
        let start = units.len();
        let slide_title = if slide_export {
            take_slide_title(&mut page.lines, &bookmarks, p)
        } else {
            None
        };
        if page.class != Class::Digital && page.class != Class::Mixed {
            units.push(Unit {
                kind: Kind::PageNote(p + 1),
                from: p + 1,
                to: p + 1,
                boxes: vec![(
                    p + 1,
                    Rect {
                        x0: 0.0,
                        top: 0.0,
                        x1: page.width,
                        bottom: page.height,
                    },
                )],
            });
            leaves_of.push((p, usize::MAX));
        }
        if matches!(page.class, Class::Scanned | Class::Visual | Class::Blank) {
            continue;
        }
        // Las imágenes que tapan texto (fondos) no participan en los cortes; se colocan
        // antes del primer bloque que empieza debajo de su borde superior.
        let text_rects: Vec<Rect> = page.lines.iter().map(Line::rect).collect();
        let mut inline: Vec<(usize, Rect)> = Vec::new();
        let mut floating: Vec<(usize, Rect)> = Vec::new();
        let mut keys: Vec<&usize> = page.attached.keys().collect();
        keys.sort();
        for &k in keys {
            let r = page.pictures[k].rect;
            if text_rects.iter().any(|t| t.overlaps(&r)) {
                floating.push((k, r));
            } else {
                inline.push((k, r));
            }
        }
        let rects: Vec<Rect> = inline.iter().map(|(_, r)| *r).collect();
        let region = Region {
            lines: &page.lines,
            pictures: &rects,
        };
        let mut items: Vec<Item> = (0..page.lines.len()).map(Item::Line).collect();
        items.extend((0..rects.len()).map(Item::Picture));
        let leaves = layout::reading_order(&region, items);
        page.columns = columns(&region, &leaves);
        let blocks = if slide_export {
            layout::slide_blocks(&region, &hints[p].0, &hints[p].1, page.width, page.height)
        } else {
            layout::blocks(&region, &leaves)
        };
        let mut page_units: Vec<(Unit, Rect, usize)> = Vec::new();
        if let Some((para, rect)) = slide_title {
            page_units.push((
                Unit {
                    kind: Kind::Para(para),
                    from: p + 1,
                    to: p + 1,
                    boxes: vec![(p + 1, rect)],
                },
                rect,
                usize::MAX - 6,
            ));
        }
        for (block, rect, leaf) in blocks {
            let block_picture = match &block {
                Block::Picture(i) => Some(inline[*i].0),
                _ => None,
            };
            if let Block::Para(q) = &block
                && q.lines.iter().any(|l| l.code.is_some_and(|c| c.wrapped))
            {
                tally.code_wrapped.push(p + 1);
            }
            let kind = match block {
                Block::Para(para) => Kind::Para(para),
                Block::Table(rows) => {
                    tally.tables.push(p + 1);
                    Kind::Table(rows)
                }
                Block::Picture(i) => Kind::Image(page.attached[&inline[i].0].clone()),
            };
            let picture = block_picture;
            page_units.push((
                Unit {
                    kind,
                    from: p + 1,
                    to: p + 1,
                    boxes: vec![(p + 1, rect)],
                },
                rect,
                leaf,
            ));
            // El texto reconocido en la imagen va detrás de ella, con su misma caja.
            if let Some(ImageOcr::Done(text)) = picture.and_then(|k| page.image_ocr.get(&k)) {
                page_units.push((
                    Unit {
                        kind: Kind::ImageText(text.clone()),
                        from: p + 1,
                        to: p + 1,
                        boxes: vec![(p + 1, rect)],
                    },
                    rect,
                    leaf,
                ));
            }
        }
        for (para, rect) in std::mem::take(&mut page.ocr_code) {
            let at = page_units
                .iter()
                .position(|(_, r, _)| r.top >= rect.top)
                .unwrap_or(page_units.len());
            page_units.insert(
                at,
                (
                    Unit {
                        kind: Kind::Para(para),
                        from: p + 1,
                        to: p + 1,
                        boxes: vec![(p + 1, rect)],
                    },
                    rect,
                    layout::CODE_FLOW,
                ),
            );
        }
        for (k, r) in floating {
            let unit = Unit {
                kind: Kind::Image(page.attached[&k].clone()),
                from: p + 1,
                to: p + 1,
                boxes: vec![(p + 1, r)],
            };
            let at = page_units
                .iter()
                .position(|(_, b, _)| b.top >= r.top - 1.0)
                .unwrap_or(page_units.len());
            page_units.insert(at, (unit, r, usize::MAX - 1));
            if let Some(ImageOcr::Done(text)) = page.image_ocr.get(&k) {
                let unit = Unit {
                    kind: Kind::ImageText(text.clone()),
                    from: p + 1,
                    to: p + 1,
                    boxes: vec![(p + 1, r)],
                };
                page_units.insert(at + 1, (unit, r, usize::MAX - 1));
            }
        }
        for (u, _, leaf) in page_units {
            units.push(u);
            leaves_of.push((p, leaf));
        }
        for line in &page.rotated {
            units.push(Unit {
                kind: Kind::Rotated(line.text()),
                from: p + 1,
                to: p + 1,
                boxes: vec![(p + 1, line.rect())],
            });
            leaves_of.push((p, usize::MAX - 2));
        }
        if slide_export && !page.class.needs_view() && page.view.is_some() {
            units.push(Unit {
                kind: Kind::View(p + 1),
                from: p + 1,
                to: p + 1,
                boxes: vec![(
                    p + 1,
                    Rect {
                        x0: 0.,
                        top: 0.,
                        x1: page.width,
                        bottom: page.height,
                    },
                )],
            });
            leaves_of.push((p, usize::MAX - 5));
        }
        if units.len() == start {
            // Página con texto solo en encabezados o pies.
            page.class = Class::Blank;
            units.push(Unit {
                kind: Kind::PageNote(p + 1),
                from: p + 1,
                to: p + 1,
                boxes: vec![(
                    p + 1,
                    Rect {
                        x0: 0.0,
                        top: 0.0,
                        x1: page.width,
                        bottom: page.height,
                    },
                )],
            });
            leaves_of.push((p, usize::MAX));
        }
    }
    tally.tables.dedup();
    // 8. Párrafos y elementos de lista que continúan en otra columna o página: la línea
    //    anterior no termina la frase y la siguiente empieza en minúscula, con el mismo
    //    formato y sin marcador de lista propio. Las notas
    //    en letra menor que quedan en medio (afiliaciones, notas al pie) se dejan
    //    después del párrafo unido.
    let mut merged: Vec<(Unit, (usize, usize))> = Vec::with_capacity(units.len());
    for (u, leaf) in units.into_iter().zip(leaves_of) {
        if !slide_export && continue_code(&mut merged, &u, leaf, &pages, &mut tally) {
            continue;
        }
        if !slide_export
            && let Kind::Para(b) = &u.kind
            && leaf.1 < layout::CODE_FLOW
            && !b.mono
            && b.marker.is_none()
            && b.lines[0]
                .text()
                .chars()
                .next()
                .is_some_and(char::is_lowercase)
        {
            let mut j = merged.len();
            // También queda detrás la vista de una página con texto OCR que empieza con
            // la continuación.
            while j > 0
                && merged.len() - j < 3
                && match &merged[j - 1].0.kind {
                    Kind::Para(n) => n.size < 0.9 * b.size && merged[j - 1].0.from + 1 >= u.from,
                    Kind::PageNote(n) => {
                        *n == u.from && matches!(pages[n - 1].class, Class::ScannedOcr | Class::Ocr)
                    }
                    _ => false,
                }
            {
                j -= 1;
            }
            if j > 0
                && let (prev, prev_leaf) = &mut merged[j - 1]
                && *prev_leaf != leaf
                && let Kind::Para(a) = &mut prev.kind
                && (a.size - b.size).abs() < 0.5
                && a.bold == b.bold
                && !a.mono
                && !terminal_text(&a.last().text())
            {
                tally.continued.push(if u.from != prev.to {
                    (prev.to, u.from)
                } else {
                    (u.from, u.from)
                });
                a.lines.extend(b.lines.iter().cloned());
                prev.to = u.to;
                union_boxes(&mut prev.boxes, &u.boxes);
                *prev_leaf = leaf;
                continue;
            }
        }
        merged.push((u, leaf));
    }
    let mut merged: Vec<Unit> = merged.into_iter().map(|(u, _)| u).collect();
    // Guion final de línea: se conserva si la palabra compuesta aparece con guion dentro
    // de alguna línea del documento (`human-generated`), se suprime si la palabra unida
    // aparece entera (`Chat-` + `GPT`), se conserva en direcciones y series y, si no, se
    // une solo entre minúsculas.
    let mut compounds: HashSet<String> = HashSet::new();
    let mut words: HashSet<String> = HashSet::new();
    for u in &merged {
        if let Kind::Para(p) = &u.kind {
            for line in &p.lines {
                let t = line.text().to_lowercase();
                words.extend(
                    t.split(|c: char| !c.is_alphanumeric())
                        .filter(|w| w.chars().count() > 2)
                        .map(str::to_string),
                );
                let chars: Vec<char> = t.chars().collect();
                for (i, &c) in chars.iter().enumerate() {
                    if c == '-'
                        && i > 0
                        && chars[i - 1].is_alphabetic()
                        && chars.get(i + 1).is_some_and(|c| c.is_alphabetic())
                    {
                        let l: String = chars[..i]
                            .iter()
                            .rev()
                            .take_while(|c| c.is_alphabetic())
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                        let r: String = chars[i + 1..]
                            .iter()
                            .take_while(|c| c.is_alphabetic())
                            .collect();
                        compounds.insert(format!("{l}-{r}"));
                    }
                }
            }
        }
    }
    for u in &mut merged {
        if let Kind::Para(p) = &mut u.kind
            && !p.mono
        {
            for k in 0..p.lines.len().saturating_sub(1) {
                let t = p.lines[k].text().to_lowercase();
                let Some(head) = t.strip_suffix('-') else {
                    continue;
                };
                let l: String = head
                    .chars()
                    .rev()
                    .take_while(|c| c.is_alphabetic())
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                let next = p.lines[k + 1].text().to_lowercase();
                let r: String = next.chars().take_while(|c| c.is_alphabetic()).collect();
                if l.is_empty() || r.is_empty() {
                    continue;
                }
                let original = p.lines[k].text();
                let left = original.rsplit(char::is_whitespace).next().unwrap_or("");
                let following = p.lines[k + 1].text();
                let right = following.split(char::is_whitespace).next().unwrap_or("");
                // Primero lo que atestigua el documento; las direcciones y las series
                // solo deciden cuando no lo hace (`creativecom-` + `mons.org` se une
                // porque «creativecommons» aparece entero).
                if compounds.contains(&format!("{l}-{r}")) {
                    p.keep_hyphen.push(k);
                } else if words.contains(&format!("{l}{r}")) {
                    p.join_hyphen.push(k);
                } else if hyphen_is_part_of(left, right) {
                    p.keep_hyphen.push(k);
                }
            }
            tally.dehyphenated += layout::join_runs(&p.runs()).1;
        }
    }
    tally.images = written.len() - furniture_images.len();
    Ok(Extraction {
        restrictions,
        pages,
        units: merged,
        furniture,
        furniture_images,
        bookmarks,
        internal_labels,
        info,
        tally,
        slide_export,
        navigation,
    })
}

/// ¿El guion de fin de línea pertenece al texto aunque la palabra compuesta no aparezca
/// en otra línea? `left` es la última palabra de la línea, con el guion, y `right` la
/// primera de la siguiente. Sí cuando la palabra forma parte de una dirección (URL,
/// ruta o correo: `https://langchain-` + `ai.github.io`) o cuando la parte anterior ya
/// lleva un guion entre letras o cifras, como en una serie (`if-then-` + `else`).
fn hyphen_is_part_of(left: &str, right: &str) -> bool {
    let head = left.strip_suffix(['-', '\u{2010}']).unwrap_or(left);
    let address = |t: &str| t.contains("://") || t.contains("www.") || t.contains(['/', '@']);
    let dotted = |t: &str| {
        let c: Vec<char> = t.chars().collect();
        c.windows(2).any(|w| w[0] == '.' && w[1].is_alphanumeric())
    };
    let chars: Vec<char> = head.chars().collect();
    let series = chars
        .windows(3)
        .any(|w| w[1] == '-' && w[0].is_alphanumeric() && w[2].is_alphanumeric());
    address(head) || address(right) || dotted(head) || dotted(right) || series
}

fn terminal_text(s: &str) -> bool {
    s.trim_end()
        .ends_with(['.', '!', '?', ':', ';', '…', '»', '"', '”', ')'])
}

/// ¿La página se leyó en varias columnas? Hay al menos dos hojas de texto corrido una
/// junto a otra.
fn columns(region: &Region, leaves: &[layout::Leaf]) -> bool {
    let spans: Vec<(f32, f32, f32, f32)> = leaves
        .iter()
        .filter(|l| !l.row && l.items.len() >= 3)
        .map(|l| {
            let rects: Vec<Rect> = l
                .items
                .iter()
                .map(|&i| match i {
                    Item::Line(k) => region.lines[k].rect(),
                    Item::Picture(k) => region.pictures[k],
                })
                .collect();
            (
                rects.iter().map(|r| r.x0).fold(f32::MAX, f32::min),
                rects.iter().map(|r| r.x1).fold(f32::MIN, f32::max),
                rects.iter().map(|r| r.top).fold(f32::MAX, f32::min),
                rects.iter().map(|r| r.bottom).fold(f32::MIN, f32::max),
            )
        })
        .collect();
    spans.iter().enumerate().any(|(i, a)| {
        spans[i + 1..]
            .iter()
            .any(|b| (a.1 <= b.0 || b.1 <= a.0) && a.2 < b.3 && b.2 < a.3)
    })
}

/// Encabezados, título y división en secciones.
pub(crate) struct Outline {
    pub(crate) headings: Vec<Option<Heading>>,
    pub(crate) title: String,
    pub(crate) title_unit: Option<usize>,
    pub(crate) title_source: TitleSource,
    /// Los encabezados proceden del esquema (marcadores) del PDF.
    pub(crate) from_bookmarks: bool,
    pub(crate) unmatched_bookmarks: usize,
    /// Encabezados inferidos por su numeración (los demás inferidos, por su tamaño).
    pub(crate) numbered: usize,
    /// Encabezados sin número inferidos por tener el formato de los numerados de primer
    /// nivel («Abstract», «References»).
    pub(crate) formatted: usize,
    /// Encabezados inferidos solo por ir en negrita, sin número ni tamaño mayor.
    pub(crate) bold: usize,
    pub(crate) split: Option<u8>,
    pub(crate) sections: Vec<Section>,
    pub(crate) by_page: bool,
}

impl Outline {
    fn hashes(&self, level: u8) -> String {
        let base = self.split.unwrap_or(0);
        "#".repeat((level.saturating_sub(base) as usize + 1).clamp(2, 6))
    }
    pub(crate) fn file(&self, k: usize) -> String {
        section_file(self.split, k)
    }
}

fn para_text(u: &Unit) -> Option<String> {
    match &u.kind {
        Kind::Para(p) => Some(match &p.marker {
            Some(m) => format!("{m} {}", p.text()),
            None => p.text(),
        }),
        _ => None,
    }
}

fn unit_chars(u: &Unit) -> usize {
    match &u.kind {
        Kind::Para(_) => para_text(u).map_or(0, |t| t.chars().count()),
        Kind::Table(rows) => rows.iter().flatten().map(|c| c.chars().count()).sum(),
        Kind::Rotated(t) => t.chars().count(),
        _ => 0,
    }
}

/// Algunos productores escriben el número y el título de un marcador como bloques
/// separados. Solo se reúnen cuando hasta cuatro párrafos contiguos de la misma
/// página reproducen exactamente el marcador; nunca se adivina un título por prefijo.
fn join_bookmark_fragments(ex: &mut Extraction) {
    let mut cursor = 0;
    for bookmark in &ex.bookmarks {
        let want = norm(&bookmark.title);
        if want.is_empty() {
            continue;
        }
        let mut found = None;
        for start in cursor..ex.units.len() {
            let first = &ex.units[start];
            if first.from != first.to || bookmark.page.is_some_and(|p| first.to < p + 1) {
                continue;
            }
            let mut acc = String::new();
            for end in start..ex.units.len().min(start + 4) {
                let unit = &ex.units[end];
                let Kind::Para(p) = &unit.kind else { break };
                if unit.from != first.from
                    || unit.to != first.to
                    || (end > start && p.marker.is_some())
                {
                    break;
                }
                if !acc.is_empty() {
                    acc.push(' ');
                }
                acc.push_str(&para_text(unit).unwrap_or_default());
                let got = norm(&acc);
                if got == want {
                    found = Some((start, end));
                    break;
                }
                if !want.starts_with(&got) {
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        if let Some((start, end)) = found {
            for _ in start..end {
                let next = ex.units.remove(start + 1);
                union_boxes(&mut ex.units[start].boxes, &next.boxes);
                if let (Kind::Para(first), Kind::Para(next)) =
                    (&mut ex.units[start].kind, next.kind)
                {
                    let offset = first.lines.len();
                    first
                        .keep_hyphen
                        .extend(next.keep_hyphen.iter().map(|n| n + offset));
                    first
                        .join_hyphen
                        .extend(next.join_hyphen.iter().map(|n| n + offset));
                    first.lines.extend(next.lines);
                    first.size = next.size;
                }
            }
            cursor = start + 1;
        }
    }
}

/// Prefijo de numeración de un marcador, que puede estar dibujado en una columna de
/// margen separada del título (y por ello no pertenecer a su párrafo).
fn unnumbered_heading(title: &str) -> Option<&str> {
    let (number, text) = title.split_once(' ')?;
    heading_number(number).then_some(text)
}

fn prepare_bookmarks(ex: &mut Extraction) {
    // Un marcador puede dividir el propio título en dos entradas consecutivas.
    // Solo se reúnen si la concatenación existe en un mismo párrafo de su página.
    let mut i = 0;
    while i + 1 < ex.bookmarks.len() {
        let a = &ex.bookmarks[i];
        let b = &ex.bookmarks[i + 1];
        let combined = format!("{} {}", a.title, b.title);
        let numbered_title = norm(&a.title).split_once(" - ").is_some_and(|(prefix, _)| {
            heading_number(prefix)
                && prefix
                    .split('.')
                    .all(|n| n.parse::<usize>().is_ok_and(|n| n < 100))
        });
        let found = numbered_title && a.page.is_some() && a.page == b.page && a.depth == b.depth
            && ex.units.iter().any(|u| u.from == u.to && Some(u.from - 1) == a.page && matches!(&u.kind, Kind::Para(p) if !p.mono && norm(&p.text()) == norm(&combined)));
        if found {
            ex.bookmarks[i].title = combined;
            ex.bookmarks.remove(i + 1);
            ex.tally.bookmark_fragments += 1;
        } else {
            i += 1;
        }
    }
    // Una capa OCR puede desplazar los asteriscos de un identificador. El marcador
    // solo repone su posición en un título de una línea, en negrita, en su página;
    // letras, resto de signos y número de asteriscos deben coincidir exactamente.
    for b in &ex.bookmarks {
        let stars = b.title.chars().filter(|c| *c == '*').count();
        if stars == 0 || stars > 8 {
            continue;
        }
        let wanted = norm(&b.title);
        let candidates: Vec<_> = ex
            .units
            .iter()
            .enumerate()
            .filter_map(|(i, u)| {
                let Kind::Para(p) = &u.kind else {
                    return None;
                };
                let got = norm(&p.text());
                (u.from == u.to
                    && Some(u.from - 1) == b.page
                    && p.bold
                    && p.lines.len() == 1
                    && got != wanted
                    && got.chars().filter(|c| *c == '*').count() == stars
                    && got.replace('*', "") == wanted.replace('*', ""))
                .then_some(i)
            })
            .collect();
        if candidates.len() == 1 {
            let Kind::Para(p) = &mut ex.units[candidates[0]].kind else {
                unreachable!()
            };
            p.lines[0].runs = vec![Run {
                text: b.title.clone(),
                bold: true,
                italic: false,
                link: None,
            }];
            ex.tally.bookmark_symbols += 1;
        }
    }
}

/// Encabezado inferido por su numeración.
#[derive(Clone, Copy, Debug)]
struct Numbered {
    /// Profundidad de la numeración: 0 para «2», «II.» o «A.»; 1 para «2.1».
    depth: u8,
    /// Tamaño de letra (en medios puntos) de la unidad.
    size: i32,
    /// Sin número, con el mismo formato que los numerados de primer nivel.
    companion: bool,
}

/// Esquema y valores de un número de sección.
#[derive(Clone, Debug, PartialEq)]
enum SectionNumber {
    /// «2», «2.1.», «A.3»; `letter` si el primer componente es la letra de un apéndice
    /// (que cuenta por su posición en el alfabeto).
    Decimal { values: Vec<u32>, letter: bool },
    /// «IV.», en mayúsculas.
    Roman(u32),
    /// «C.» o «C)», sin más componentes; `signed` es falso para la letra sola, que solo
    /// cuenta como apéndice.
    Letter { n: u32, signed: bool },
}

fn section_number(token: &str) -> Option<SectionNumber> {
    if let Some(body) = token.strip_suffix(['.', ')'])
        && !body.is_empty()
        && body.len() <= 5
        && body.chars().all(|c| matches!(c, 'I' | 'V' | 'X'))
        // «V.» y «X.» son antes letras que números romanos.
        && (body.len() > 1 || body == "I")
    {
        return roman(body).map(SectionNumber::Roman);
    }
    // «C)»: la letra de un subapartado con paréntesis.
    if let Some(body) = token.strip_suffix(')')
        && body.len() == 1
        && body.chars().all(|c| c.is_ascii_uppercase())
    {
        let n = body.chars().next()? as u32 - 'A' as u32 + 1;
        return Some(SectionNumber::Letter { n, signed: true });
    }
    let body = token.strip_suffix('.').unwrap_or(token);
    let parts: Vec<&str> = body.split('.').collect();
    let letter = parts[0].len() == 1 && parts[0].chars().all(|c| c.is_ascii_uppercase());
    if letter && parts.len() == 1 {
        let n = parts[0].chars().next()? as u32 - 'A' as u32 + 1;
        return Some(SectionNumber::Letter {
            n,
            signed: token.len() == 2,
        });
    }
    let mut values = Vec::new();
    for (k, part) in parts.iter().enumerate() {
        if k == 0 && letter {
            values.push(part.chars().next()? as u32 - 'A' as u32 + 1);
        } else if (1..=2).contains(&part.len()) && part.chars().all(|c| c.is_ascii_digit()) {
            values.push(part.parse().ok()?);
        } else {
            return None;
        }
    }
    (values.iter().all(|&v| v > 0) && values.len() <= 4)
        .then_some(SectionNumber::Decimal { values, letter })
}

/// Mínimo de títulos en negrita, sin número ni tamaño mayor, para estructurar un documento.
const BOLD_HEADINGS_MIN: usize = 3;
/// Un título en negrita no llega al ancho del párrafo que lo sigue: una línea en negrita
/// que lo ocupa entero es un fragmento de frase destacado.
const BOLD_HEADING_WIDTH: f32 = 0.85;

/// Títulos que se distinguen del texto solo por ir en negrita, con el tamaño del texto
/// corriente y sin número (listas de licencias, contratos, agradecimientos). Se usan
/// cuando el documento no tiene marcadores, numeración ni tamaños de título que lo
/// estructuren. Un candidato es un párrafo de una o dos líneas, todo en negrita y sin
/// letra monoespaciada, de hasta `INFERRED_HEADING_MAX_CHARS` caracteres, con letras, sin
/// marcador de lista, con el tamaño del texto corriente (medio punto arriba o abajo) y que
/// no termina en puntuación de frase; el siguiente párrafo con texto no va en negrita, no
/// empieza en minúscula (los rótulos de un diagrama sí van seguidos de su texto), es más
/// largo, y cada línea del título es más estrecha que la más ancha de los tres párrafos
/// siguientes (`BOLD_HEADING_WIDTH`). Hacen falta al menos `BOLD_HEADINGS_MIN` y no más de un tercio de los
/// párrafos: con menos son énfasis sueltos, y con más la negrita es el texto.
fn bold_headings(units: &[Unit], body: i32) -> Vec<usize> {
    fn para(u: &Unit) -> Option<&Para> {
        match &u.kind {
            Kind::Para(p) => Some(p),
            _ => None,
        }
    }
    let paras = units.iter().filter(|u| para(u).is_some()).count();
    // Ancho habitual de una línea del texto corriente: el percentil 90 de las líneas
    // que no van en negrita. Un título seguido de una línea corta («Copyright …») se
    // mide contra él.
    let mut widths: Vec<f32> = units
        .iter()
        .filter_map(para)
        .flat_map(|p| &p.lines)
        .filter(|l| !l.bold)
        .map(|l| l.x1 - l.x0)
        .collect();
    widths.sort_unstable_by(f32::total_cmp);
    let line = widths
        .get(widths.len() * 9 / 10)
        .copied()
        .unwrap_or_default();
    let found: Vec<usize> = (0..units.len())
        .filter(|&i| {
            let Some(p) = para(&units[i]) else {
                return false;
            };
            let t = p.text();
            let t = t.trim();
            let size = (p.size * 2.0).round() as i32;
            let shape = p.marker.is_none()
                && !p.mono
                && p.lines.len() <= 2
                && p.lines.iter().all(|l| l.bold)
                && (size - body).abs() <= 1
                && t.chars().count() <= INFERRED_HEADING_MAX_CHARS
                && t.chars().any(char::is_alphabetic)
                && !t.ends_with(['.', ',', ';', '!', '?'])
                && (!t.ends_with(':') || !t.chars().any(char::is_lowercase));
            if !shape {
                return false;
            }
            let mut after = units[i + 1..].iter().filter(|u| unit_chars(u) > 0);
            let next = after.next();
            let window: Vec<&Para> = next
                .into_iter()
                .chain(after.take(2))
                .filter_map(para)
                .collect();
            let width = window
                .iter()
                .flat_map(|n| &n.lines)
                .map(|l| l.x1 - l.x0)
                .fold(line, f32::max);
            let following: usize = window.iter().map(|n| n.text().chars().count()).sum();
            next.and_then(para).is_some_and(|n| {
                let text = n.text();
                !n.lines.iter().all(|l| l.bold)
                    && !text.trim_start().starts_with(char::is_lowercase)
                    && following > t.chars().count()
                    && p.lines
                        .iter()
                        .all(|l| l.x1 - l.x0 < BOLD_HEADING_WIDTH * width)
            })
        })
        .collect();
    if found.len() < BOLD_HEADINGS_MIN || found.len() * 3 > paras {
        return Vec::new();
    }
    found
}

/// Encabezados de un documento sin marcadores que los numera («1 Introduction»,
/// «2.3 Results», «IV. EXPERIMENTS», «A. Proofs»), aunque tengan el tamaño del texto.
///
/// Un candidato es un párrafo breve (hasta dos líneas y 150 caracteres, sin puntuación
/// final) que empieza por un número de sección seguido de un título en mayúscula, con
/// formato propio (todo en negrita, todo en cursiva o el título en mayúsculas) y una
/// letra de al menos el 75 % del texto corriente. Solo hay encabezados numerados si al
/// menos tres de primer nivel siguen la serie desde el principio (1, 2, 3 o I, II, III),
/// cada uno separado del anterior por al menos 100 caracteres de otro texto. Un número
/// de varios componentes es encabezado si su primer componente es el de la sección en
/// la que aparece; una letra sola, de un nivel por debajo si la numeración principal es
/// romana, o de primer nivel tras la última sección (apéndices) si sigue su serie desde
/// la A. Los párrafos de una línea sin número con el mismo tamaño y formato que los de
/// primer nivel (en negrita o en mayúsculas), seguidos de texto que no es candidato y
/// que suma al menos 80 caracteres hasta el siguiente, son encabezados de primer
/// nivel: «Abstract», «References». Antes de la primera sección numerada solo puede
/// serlo el último candidato.
fn numbered_headings(units: &[Unit], body: i32) -> Vec<Option<Numbered>> {
    struct Candidate {
        number: Option<SectionNumber>,
        size: i32,
        bold: bool,
        upper: bool,
    }
    let style = |u: &Unit| -> Option<(String, Candidate)> {
        let Kind::Para(p) = &u.kind else { return None };
        let text = para_text(u)?;
        let text = text.trim();
        if p.mono
            || p.lines.len() > 2
            || text.chars().count() > INFERRED_HEADING_MAX_CHARS
            || text.ends_with(['.', ',', ';', ':'])
            || ((p.size * 2.0).round() as i32) * 4 < body * 3
        {
            return None;
        }
        let runs = p.runs();
        let visible = |r: &&Run| r.text.chars().any(char::is_alphanumeric);
        let bold = runs.iter().filter(visible).all(|r| r.bold);
        let italic = runs.iter().filter(visible).all(|r| r.italic);
        let (token, title) = text.split_once(' ').unwrap_or(("", text));
        let number = section_number(token);
        let title = if number.is_some() { title.trim() } else { text };
        let letters: Vec<char> = title.chars().filter(|c| c.is_alphabetic()).collect();
        let upper = letters.len() >= 3 && letters.iter().all(|c| c.is_uppercase());
        if !title.starts_with(char::is_uppercase) || !(bold || italic || upper) {
            return None;
        }
        Some((
            text.to_string(),
            Candidate {
                number,
                size: (p.size * 2.0).round() as i32,
                bold,
                upper,
            },
        ))
    };
    let candidates: Vec<Option<Candidate>> =
        units.iter().map(|u| style(u).map(|(_, c)| c)).collect();
    // Caracteres acumulados de las unidades que no son candidatas, para contar en tiempo
    // constante el texto entre dos.
    let mut plain = vec![0usize; units.len() + 1];
    for (i, c) in candidates.iter().enumerate() {
        plain[i + 1] = plain[i]
            + if c.is_none() {
                unit_chars(&units[i])
            } else {
                0
            };
    }
    let text_between = |a: usize, b: usize| -> usize {
        if b > a + 1 {
            plain[b] - plain[a + 1]
        } else {
            0
        }
    };
    // Serie de primer nivel: decimal de un componente o romana; en la romana, «V.» y
    // «X.» (que se leen como letras) valen 5 y 10.
    let top_value = |c: &Candidate, roman_scheme: bool| match (&c.number, roman_scheme) {
        (
            Some(SectionNumber::Decimal {
                values,
                letter: false,
            }),
            false,
        ) if values.len() == 1 => Some(values[0]),
        (Some(SectionNumber::Roman(n)), true) => Some(*n),
        (
            Some(SectionNumber::Letter {
                n: 22,
                signed: true,
            }),
            true,
        ) => Some(5),
        (
            Some(SectionNumber::Letter {
                n: 24,
                signed: true,
            }),
            true,
        ) => Some(10),
        _ => None,
    };
    // La serie se arma desde cada candidato que vale 1 (hasta `MAX_STARTS`), no solo
    // desde el primero: una afiliación «1 Stanford University» en cursiva no debe
    // quitarle el puesto a «1 Introduction». Gana la serie más larga; a igual longitud,
    // la de formato más uniforme (más miembros con el mismo tamaño, negrita y
    // mayúsculas) y, después, la que empieza antes.
    const MAX_STARTS: usize = 16;
    let chain_from = |start: usize, roman_scheme: bool| -> Vec<usize> {
        let mut chain = vec![start];
        for (i, c) in candidates.iter().enumerate().skip(start + 1) {
            let Some(c) = c else { continue };
            let Some(v) = top_value(c, roman_scheme) else {
                continue;
            };
            let next = chain.len() as u32 + 1;
            if v == next
                && chain
                    .last()
                    .is_some_and(|&prev| text_between(prev, i) >= 100)
            {
                chain.push(i);
            }
        }
        chain
    };
    let uniform = |chain: &[usize]| -> usize {
        let styles: Vec<(i32, bool, bool)> = chain
            .iter()
            .filter_map(|&i| candidates[i].as_ref())
            .map(|c| (c.size, c.bold, c.upper))
            .collect();
        styles
            .iter()
            .map(|s| styles.iter().filter(|t| *t == s).count())
            .max()
            .unwrap_or(0)
    };
    let mut best: Vec<usize> = Vec::new();
    let mut best_key = (0usize, 0usize);
    let mut best_roman = false;
    for roman_scheme in [false, true] {
        let starts = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.as_ref()
                    .is_some_and(|c| top_value(c, roman_scheme) == Some(1))
            })
            .map(|(i, _)| i)
            .take(MAX_STARTS);
        for start in starts {
            let chain = chain_from(start, roman_scheme);
            let key = (chain.len(), uniform(&chain));
            if key > best_key {
                best_key = key;
                best = chain;
                best_roman = roman_scheme;
            }
        }
    }
    let mut out: Vec<Option<Numbered>> = vec![None; units.len()];
    if best.len() < 3 {
        return out;
    }
    let first = candidates[best[0]].as_ref().expect("candidato");
    let (top_size, top_bold, top_upper) = (first.size, first.bold, first.upper);
    for &i in &best {
        out[i] = Some(Numbered {
            depth: 0,
            size: candidates[i].as_ref().map_or(top_size, |c| c.size),
            companion: false,
        });
    }
    // Subapartados de cada sección y apéndices tras la última.
    let last_top = *best.last().expect("serie");
    let mut section = 0u32;
    let mut letter = 0u32;
    let mut appendix: Option<(u32, usize)> = None;
    for (i, c) in candidates.iter().enumerate() {
        if let Some(pos) = best.iter().position(|&b| b == i) {
            section = pos as u32 + 1;
            letter = 0;
            continue;
        }
        let Some(c) = c else { continue };
        let depth = match &c.number {
            Some(SectionNumber::Decimal {
                values,
                letter: false,
            }) if values.len() >= 2 && !best_roman && values[0] == section => {
                Some(values.len() - 1)
            }
            Some(SectionNumber::Decimal {
                values,
                letter: true,
            }) if values.len() >= 2 && appendix.is_some_and(|(n, _)| n == values[0]) => {
                Some(values.len() - 1)
            }
            Some(SectionNumber::Letter { n, signed: true })
                if best_roman && section > 0 && *n == letter + 1 =>
            {
                letter = *n;
                Some(1)
            }
            Some(SectionNumber::Letter { n, .. })
                if !best_roman
                    && i > last_top
                    && *n == appendix.map_or(1, |(a, _)| a + 1)
                    && appendix.is_none_or(|(_, at)| text_between(at, i) >= 100) =>
            {
                appendix = Some((*n, i));
                Some(0)
            }
            _ => None,
        };
        if let Some(depth) = depth {
            out[i] = Some(Numbered {
                depth: depth as u8,
                size: c.size,
                companion: false,
            });
        }
    }
    // Encabezados sin número con el formato de los de primer nivel.
    if top_bold || top_upper {
        for i in 0..units.len() {
            let Some(c) = &candidates[i] else { continue };
            let Kind::Para(p) = &units[i].kind else {
                continue;
            };
            if out[i].is_some()
                || c.number.is_some()
                || p.lines.len() != 1
                || p.marker.is_some()
                || (c.size - top_size).abs() > 1
                || c.bold != top_bold
                || (top_upper && !c.upper)
            {
                continue;
            }
            let next = (i + 1..units.len()).find(|&k| unit_chars(&units[k]) > 0);
            let until = (i + 1..units.len())
                .find(|&k| candidates[k].is_some())
                .unwrap_or(units.len());
            // Antes de la primera sección solo vale el inmediato anterior («Abstract»), no
            // los nombres de los autores en negrita.
            let before = i < best[0] && until < best[0];
            // Entre dos secciones numeradas, una línea en negrita es un rótulo del texto
            // («Theorem», «Proof»), no un encabezado de primer nivel; y los rótulos con
            // número («Algorithm 1», «Table 3») tampoco lo son tras la última.
            let inside = i > best[0] && i < last_top;
            let labelled =
                para_text(&units[i]).is_some_and(|t| t.chars().any(|c| c.is_ascii_digit()));
            if !before
                && !inside
                && !labelled
                && next.is_some_and(|k| candidates[k].is_none())
                && text_between(i, until) >= 80
            {
                out[i] = Some(Numbered {
                    depth: 0,
                    size: c.size,
                    companion: true,
                });
            }
        }
    }
    out
}

pub(crate) fn outline(ex: &mut Extraction, filename: &str) -> Outline {
    if ex.slide_export {
        return slide_outline(ex, filename);
    }
    prepare_bookmarks(ex);
    join_bookmark_fragments(ex);
    // Encabezados del esquema: cada marcador se busca, en orden, como un párrafo con el
    // mismo texto (o como sus primeras líneas) a partir de su página de destino.
    let mut headings: Vec<Option<Heading>> = vec![None; ex.units.len()];
    let mut matched = 0;
    let mut cursor = 0;
    let mut splits: Vec<(usize, usize)> = Vec::new();
    for b in &ex.bookmarks {
        let want = norm(&b.title);
        if want.is_empty() {
            continue;
        }
        let found = (cursor..ex.units.len()).find_map(|i| {
            let u = &ex.units[i];
            if b.page.is_some_and(|p| u.to < p + 1) {
                return None;
            }
            let Kind::Para(p) = &u.kind else { return None };
            // Solo en la página de destino se admite el texto exacto sin el número
            // inicial del marcador. El número impreso se conserva donde lo leyó el
            // maquetador; no se añade al título ni se borra otra unidad.
            let short = b
                .page
                .filter(|p| u.from == p + 1)
                .and_then(|_| unnumbered_heading(&want));
            // También el párrafo con un número de sección delante de un marcador sin
            // número («1 Introduction» frente a «Introduction»), en su página.
            let numbered = |text: &str| {
                b.page.is_some_and(|p| u.from == p + 1)
                    && text.split_once(' ').is_some_and(|(n, rest)| {
                        section_number(&n.to_ascii_uppercase()).is_some() && rest == want
                    })
            };
            let matches = |text: &str| text == want || short == Some(text) || numbered(text);
            if matches(&norm(&para_text(u)?)) {
                return Some((i, p.lines.len()));
            }
            // Las primeras líneas del párrafo forman el título.
            let mut acc = String::new();
            for (k, line) in p.lines.iter().enumerate().take(p.lines.len() - 1) {
                acc.push_str(&line.text());
                acc.push(' ');
                if matches(&norm(&acc)) {
                    return Some((i, k + 1));
                }
                if !want.starts_with(&norm(&acc))
                    && !short.is_some_and(|s| s.starts_with(&norm(&acc)))
                {
                    break;
                }
            }
            None
        });
        if let Some((i, k)) = found {
            matched += 1;
            cursor = i + 1;
            splits.push((i, k));
            headings[i] = Some(Heading {
                level: b.depth + 1,
                inferred: false,
            });
        }
    }
    let usable = ex
        .bookmarks
        .iter()
        .filter(|b| !norm(&b.title).is_empty())
        .count();
    let from_bookmarks = usable >= 2 && matched * 5 >= usable * 4;
    let mut numbered = 0;
    let mut formatted = 0;
    let mut bold = 0;
    if from_bookmarks {
        // Un párrafo cuyo comienzo es el título de un marcador se divide.
        for &(i, k) in splits.iter().rev() {
            let Kind::Para(p) = &ex.units[i].kind else {
                continue;
            };
            if k >= p.lines.len() {
                continue;
            }
            let mut head = p.clone();
            let mut tail = p.clone();
            head.lines.truncate(k);
            tail.lines.drain(..k);
            tail.marker = None;
            // En una sola página, cada parte tiene la caja de sus líneas; si el párrafo
            // cruza páginas, las dos conservan la del párrafo entero.
            let (from, to) = (ex.units[i].from, ex.units[i].to);
            let part = |lines: &[Line], whole: &[(usize, Rect)]| match lines_box(lines) {
                Some(r) if from == to => vec![(from, r)],
                _ => whole.to_vec(),
            };
            let rest = Unit {
                boxes: part(&tail.lines, &ex.units[i].boxes),
                kind: Kind::Para(tail),
                from,
                to,
            };
            ex.units[i].boxes = part(&head.lines, &ex.units[i].boxes);
            ex.units[i].kind = Kind::Para(head);
            ex.units.insert(i + 1, rest);
            headings.insert(i + 1, None);
        }
    } else {
        headings = vec![None; ex.units.len()];
        // Tamaño del texto corriente: el más frecuente por caracteres.
        let mut weights: HashMap<i32, usize> = HashMap::new();
        for u in &ex.units {
            if let Kind::Para(p) = &u.kind {
                *weights.entry((p.size * 2.0).round() as i32).or_default() += unit_chars(u);
            }
        }
        let body = weights
            .iter()
            .max_by_key(|(s, w)| (**w, std::cmp::Reverse(**s)))
            .map(|(s, _)| *s);
        let candidate = |u: &Unit| -> Option<i32> {
            let Kind::Para(p) = &u.kind else { return None };
            let t = para_text(u)?;
            let size = (p.size * 2.0).round() as i32;
            (t.chars().count() <= INFERRED_HEADING_MAX_CHARS
                && p.lines.len() <= 3
                && !p.mono
                && t.chars().any(char::is_alphabetic)
                && !t.trim_end().ends_with(['.', ',', ';', ':'])
                && body.is_some_and(|b| size as f32 >= b as f32 * 1.1))
            .then_some(size)
        };
        let mut sizes: Vec<i32> = ex.units.iter().filter_map(candidate).collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        sizes.dedup();
        let found = body
            .map(|b| numbered_headings(&ex.units, b))
            .unwrap_or_default();
        match found
            .iter()
            .flatten()
            .find(|n| n.depth == 0 && !n.companion)
        {
            None => {
                let levels: HashMap<i32, u8> = sizes
                    .into_iter()
                    .take(6)
                    .enumerate()
                    .map(|(k, s)| (s, k as u8 + 1))
                    .collect();
                for (i, u) in ex.units.iter().enumerate() {
                    if let Some(level) = candidate(u).and_then(|s| levels.get(&s)) {
                        headings[i] = Some(Heading {
                            level: *level,
                            inferred: true,
                        });
                    }
                }
                if let Some(b) = body {
                    let level = (levels.len() as u8 + 1).min(6);
                    for i in bold_headings(&ex.units, b) {
                        if headings[i].is_none() {
                            bold += 1;
                            headings[i] = Some(Heading {
                                level,
                                inferred: true,
                            });
                        }
                    }
                }
            }
            Some(first) => {
                // Los tamaños mayores que el de los encabezados numerados de primer
                // nivel (el título) conservan su rango; los numerados siguen por su
                // profundidad, y los demás por tamaño, debajo de ellos.
                let top = first.size;
                let above = sizes.iter().filter(|&&s| s > top).count();
                let below: Vec<i32> = sizes.iter().copied().filter(|&s| s < top).collect();
                for (i, u) in ex.units.iter().enumerate() {
                    let level = if let Some(n) = &found[i] {
                        if n.companion {
                            formatted += 1;
                        } else {
                            numbered += 1;
                        }
                        above + 1 + n.depth as usize
                    } else if let Some(s) = candidate(u) {
                        match sizes.iter().position(|&x| x == s) {
                            Some(k) if s > top => k + 1,
                            _ if s == top => above + 1,
                            _ => above + 2 + below.iter().position(|&x| x == s).unwrap_or(0),
                        }
                    } else {
                        continue;
                    };
                    headings[i] = Some(Heading {
                        level: level.min(6) as u8,
                        inferred: true,
                    });
                }
            }
        }
    }
    let n = ex.units.len();
    let has_text = |i: usize| unit_chars(&ex.units[i]) > 0;
    // Título: el primer encabezado de la primera página, si le sigue directamente otro
    // de igual o mayor rango o si es el único de su nivel y supera a todos los demás.
    let mut title_unit = None;
    let mut title_source = TitleSource::Filename;
    if let Some(f) = (0..n).find(|&i| headings[i].is_some() && ex.units[i].from == 1) {
        let h = headings[f].expect("encabezado");
        let next = (f + 1..n).find(|&i| has_text(i));
        let first_text = (0..n).find(|&i| has_text(i)) == Some(f);
        if first_text && next.is_some_and(|x| headings[x].is_some_and(|y| y.level <= h.level)) {
            title_unit = Some(f);
            title_source = TitleSource::Heading;
        } else if headings
            .iter()
            .enumerate()
            .all(|(i, x)| i == f || x.is_none_or(|x| x.level > h.level))
        {
            title_unit = Some(f);
            title_source = TitleSource::LoneHeading;
        }
    }
    let title = match title_unit {
        Some(t) => para_text(&ex.units[t]).unwrap_or_default(),
        None => match &ex.info.title {
            Some(t) => {
                title_source = TitleSource::Metadata;
                t.clone()
            }
            None => filename.to_string(),
        },
    };
    let total: usize = ex.units.iter().map(unit_chars).sum();
    let mut counts: HashMap<u8, usize> = HashMap::new();
    for (i, h) in headings.iter().enumerate() {
        if let Some(h) = h
            && Some(i) != title_unit
        {
            *counts.entry(h.level).or_default() += 1;
        }
    }
    // División: el nivel más alto con al menos dos encabezados, salvo que su primer
    // encabezado llegue después de otros de menor rango (un «¡Gracias!» de cierre en
    // letra más grande que los títulos de cada parte no divide el documento).
    let first_of = |level: u8| {
        (0..n).find(|&i| Some(i) != title_unit && headings[i].is_some_and(|h| h.level == level))
    };
    let split = if total < BRIEF_MAX_CHARS {
        None
    } else {
        let mut levels: Vec<u8> = counts
            .iter()
            .filter(|(_, c)| **c >= 2)
            .map(|(l, _)| *l)
            .collect();
        levels.sort_unstable();
        levels
            .iter()
            .copied()
            .find(|&l| {
                let first = first_of(l).unwrap_or(0);
                !(0..first)
                    .any(|i| Some(i) != title_unit && headings[i].is_some_and(|h| h.level > l))
            })
            .or(levels.first().copied())
    };
    let mut sections = Vec::new();
    let body: Vec<usize> = (0..n).filter(|&i| Some(i) != title_unit).collect();
    match split {
        None => sections.push(Section {
            title: title.clone(),
            heading: None,
            from: 0,
            to: n.saturating_sub(1),
            preamble: false,
            inferred: false,
        }),
        Some(l) => {
            let starts: Vec<usize> = body
                .iter()
                .copied()
                .filter(|&i| headings[i].is_some_and(|h| h.level == l))
                .collect();
            let first = starts[0];
            if body.iter().any(|&i| i < first) {
                let from = body[0];
                sections.push(Section {
                    title: title.clone(),
                    heading: None,
                    from,
                    to: first - 1,
                    preamble: true,
                    inferred: false,
                });
            }
            for (k, &s) in starts.iter().enumerate() {
                let to = starts.get(k + 1).map_or(n - 1, |x| x - 1);
                sections.push(Section {
                    title: para_text(&ex.units[s]).unwrap_or_default(),
                    heading: Some(s),
                    from: s,
                    to,
                    preamble: false,
                    inferred: headings[s].is_some_and(|h| h.inferred),
                });
            }
        }
    }
    Outline {
        headings,
        title,
        title_unit,
        title_source,
        from_bookmarks,
        unmatched_bookmarks: if from_bookmarks { usable - matched } else { 0 },
        numbered,
        formatted,
        bold,
        split,
        sections,
        by_page: false,
    }
}

fn slide_outline(ex: &mut Extraction, filename: &str) -> Outline {
    let effective: Vec<_> = ex
        .bookmarks
        .iter()
        .filter_map(|b| {
            let title = slide_label(&b.title)?;
            (!title.is_empty()).then(|| Bookmark {
                title: title.into(),
                page: b.page,
                depth: 0,
            })
        })
        .collect();
    let original = std::mem::replace(&mut ex.bookmarks, effective);
    join_bookmark_fragments(ex);
    let mut headings = vec![None; ex.units.len()];
    let mut sections = Vec::new();
    let mut matched = 0;
    for page in 1..=ex.pages.len() {
        let indices: Vec<_> = ex
            .units
            .iter()
            .enumerate()
            .filter(|(_, u)| u.from == page && u.to == page)
            .map(|(i, _)| i)
            .collect();
        if indices.is_empty() {
            continue;
        }
        let desired = ex.bookmarks.iter().find(|b| b.page == Some(page - 1));
        let found = desired.and_then(|b| {
            indices.iter().copied().find(|&i| {
                para_text(&ex.units[i])
                    .is_some_and(|t| slide_title_key(&t) == slide_title_key(&b.title))
            })
        });
        if found.is_some() {
            matched += 1;
        }
        let heading=found.or_else(||indices.iter().copied().filter(|&i| matches!(&ex.units[i].kind,Kind::Para(p) if !p.mono&&p.text().chars().filter(|c|c.is_alphabetic()).count()>=3&&p.text().chars().count()<=500)).max_by(|&a,&b| {
            let size=|i: usize|match &ex.units[i].kind {Kind::Para(p)=>p.size,_=>0.};size(a).total_cmp(&size(b)).then(b.cmp(&a))
        }));
        let title = match (found, desired) {
            (Some(_), Some(b)) => b.title.clone(),
            _ => heading
                .and_then(|i| para_text(&ex.units[i]))
                .unwrap_or_else(|| format!("Página {page}")),
        };
        if let Some(i) = heading {
            headings[i] = Some(Heading {
                level: 1,
                inferred: found.is_none(),
            });
        }
        sections.push(Section {
            title,
            heading,
            from: indices[0],
            to: *indices.last().unwrap(),
            preamble: false,
            inferred: found.is_none(),
        });
    }
    ex.bookmarks = original;
    let title = ex.info.title.clone().unwrap_or_else(|| {
        sections
            .first()
            .map_or_else(|| filename.into(), |s| s.title.clone())
    });
    Outline {
        headings,
        title,
        title_unit: None,
        title_source: if ex.info.title.is_some() {
            TitleSource::Metadata
        } else {
            TitleSource::Heading
        },
        from_bookmarks: true,
        unmatched_bookmarks: ex.bookmarks.len() - matched,
        numbered: 0,
        formatted: 0,
        bold: 0,
        split: Some(1),
        sections,
        by_page: true,
    }
}

/// Texto de los tramos con su énfasis en Markdown.
fn runs_md(runs: &[Run]) -> String {
    let (runs, _) = layout::join_runs(runs);
    let runs = punctuation_emphasis(runs);
    let mut out = String::new();
    for r in &runs {
        let text = escape_inline(&r.text);
        let core = text.trim();
        let lead = &text[..text.len() - text.trim_start().len()];
        let trail = &text[text.trim_end().len()..];
        if core.is_empty() {
            out.push_str(&text);
            continue;
        }
        let mark = match (r.bold, r.italic) {
            (true, true) => "***",
            (true, false) => "**",
            (false, true) => "*",
            (false, false) => "",
        };
        let core = format!("{mark}{core}{mark}");
        // Enlaces de las anotaciones (plan 3, I5): los internos se resuelven al escribir
        // el concepto, cuando se sabe qué concepto contiene cada página.
        let core = match r.link.as_deref() {
            None => core,
            Some(UNRESOLVED_DEST) => format!("{core} {UNRESOLVED}"),
            Some(d) => match d.strip_prefix(read::PAGE_LINK) {
                Some(page) => pending_link(page, &core),
                None if d.contains([' ', '(', ')', '<', '>']) => {
                    format!("[{core}](<{}>)", d.replace(['<', '>'], ""))
                }
                None => format!("[{core}]({d})"),
            },
        };
        out.push_str(&format!("{lead}{core}{trail}"));
    }
    out
}

/// Un tramo sin letras ni cifras pierde el énfasis que no comparte con ninguno de sus
/// vecinos: el punto decimal de una fórmula, en la cursiva matemática, no parte la
/// cifra («−0*.*56»).
fn punctuation_emphasis(runs: Vec<Run>) -> Vec<Run> {
    let bare = |r: &Run| !r.text.chars().any(char::is_alphanumeric);
    let mut styled = runs.clone();
    for i in 0..runs.len() {
        if !bare(&runs[i]) {
            continue;
        }
        let prev = runs[..i].iter().rev().find(|r| !bare(r));
        let next = runs[i + 1..].iter().find(|r| !bare(r));
        let shared = |f: fn(&Run) -> bool| prev.is_some_and(f) || next.is_some_and(f);
        styled[i].bold &= shared(|r| r.bold);
        styled[i].italic &= shared(|r| r.italic);
    }
    let mut out: Vec<Run> = Vec::new();
    for r in styled {
        match out.last_mut() {
            Some(o) if (o.bold, o.italic, &o.link) == (r.bold, r.italic, &r.link) => {
                o.text.push_str(&r.text)
            }
            _ => out.push(r),
        }
    }
    out
}

struct Render<'a> {
    ex: &'a Extraction,
    outline: &'a Outline,
    inferred: Vec<usize>,
}

impl Render<'_> {
    /// Marcador del bloque formado por las unidades `first..=last` (una lista contigua
    /// las agrupa): `u-N` o `u-N-M`, con sus páginas y su caja en cada una.
    fn marker(&self, out: &mut String, spans: &mut Vec<Span>, first: usize, last: usize) {
        let units = &self.ex.units;
        let id = if first == last {
            format!("u-{}", first + 1)
        } else {
            format!("u-{}-{}", first + 1, last + 1)
        };
        let mut boxes = Vec::new();
        for u in &units[first..=last] {
            union_boxes(&mut boxes, &u.boxes);
        }
        // Una imagen puede salirse de la página (sangrado): la caja es la parte visible.
        for (p, r) in boxes.iter_mut() {
            let page = &self.ex.pages[*p - 1];
            r.x0 = r.x0.clamp(0.0, page.width);
            r.x1 = r.x1.clamp(r.x0, page.width);
            r.top = r.top.clamp(0.0, page.height);
            r.bottom = r.bottom.clamp(r.top, page.height);
        }
        if !spans.iter().any(|s| s.id == id) {
            spans.push(Span {
                id: id.clone(),
                from: units[first].from,
                to: units[last].to,
                boxes,
            });
        }
        out.push_str(&format!("<!-- okf-source-span: {id} -->\n"));
    }

    /// Nota única del concepto sobre su texto OCR: de qué páginas procede, de qué OCR y
    /// que no se ha verificado. `elsewhere` son las páginas cuya vista está en el concepto
    /// donde empiezan.
    fn ocr_note(&self, transcribed: &[usize], elsewhere: &[usize]) -> Option<String> {
        if transcribed.is_empty() {
            return None;
        }
        let pages = |ns: &[usize]| {
            let one = ns.len() == 1;
            format!(
                "{} {}",
                if one { "la" } else { "las" },
                pages_phrase(ns).to_lowercase()
            )
        };
        let (mut layer, mut confidences, mut low) = (false, Vec::new(), 0);
        for &p in transcribed {
            match &self.ex.pages[p - 1].ocr {
                Some(Ocr::Done {
                    confidence,
                    low_lines,
                    ..
                }) => {
                    confidences.push(*confidence);
                    low += low_lines;
                }
                _ => layer = true,
            }
        }
        let local = match confidences.iter().copied().reduce(f32::min) {
            Some(min) => {
                let max = confidences.iter().copied().fold(min, f32::max);
                let range = if percent(min) == percent(max) {
                    percent(min)
                } else {
                    format!("entre {} y {}", percent(min), percent(max))
                };
                Some(format!("OCR local del servicio (confianza media {range})"))
            }
            None => None,
        };
        let origin = match (layer, local) {
            (true, Some(local)) => format!("la capa de OCR previo del PDF y del {local}"),
            (true, None) => "la capa de OCR previo del PDF".to_string(),
            (false, Some(local)) => local,
            (false, None) => unreachable!("hay páginas transcritas"),
        };
        let mut note = format!(
            "> El texto de {} procede de {origin} y su exactitud no se ha verificado; la vista de cada página, en su posición, es la referencia.",
            pages(transcribed)
        );
        if low > 0 {
            note.push_str(&format!(" {low} línea(s) tienen confianza baja."));
        }
        if !elsewhere.is_empty() {
            note.push_str(&format!(
                " La vista de {} está en el concepto donde empieza.",
                pages(elsewhere)
            ));
        }
        note.push_str("\n\n");
        Some(note)
    }

    fn page_note(&self, p: usize) -> String {
        let page = &self.ex.pages[p - 1];
        let view = page
            .view
            .as_ref()
            .map(|v| format!("![Vista de la página {p}](../{v})\n"))
            .unwrap_or_default();
        // Una página con texto OCR solo lleva su vista: la nota que declara ese texto
        // como no verificado es una por concepto, bajo su título, y no parte el texto.
        if matches!(page.class, Class::ScannedOcr | Class::Ocr) {
            return match page.view {
                Some(_) => view,
                None => format!("{GENERATED}\n> No se pudo generar la vista de la página {p}.\n"),
            };
        }
        let note = match (page.class, &page.ocr) {
            (Class::Scanned, None) => "> Página escaneada sin capa de texto: su contenido solo está en la imagen; no se aplicó OCR.".to_string(),
            (Class::Scanned, Some(Ocr::Skipped(Budget::Pages))) => "> Página escaneada sin capa de texto: su contenido solo está en la imagen; no se aplicó OCR porque el documento supera el límite de páginas con OCR.".to_string(),
            (Class::Scanned, Some(Ocr::Skipped(Budget::Time))) => "> Página escaneada sin capa de texto: su contenido solo está en la imagen; no se aplicó OCR porque se agotó el tiempo reservado al OCR.".to_string(),
            (Class::Scanned, Some(Ocr::Empty)) => "> Página escaneada sin capa de texto: el OCR no reconoció texto; su contenido solo está en la imagen.".to_string(),
            (Class::Scanned, Some(_)) => "> Página escaneada sin capa de texto: el OCR falló; su contenido solo está en la imagen.".to_string(),
            (Class::Visual, _) => "> Página sin texto con contenido gráfico: se conserva su vista.".to_string(),
            _ if !page.furniture.is_empty() => format!("_Página {p} sin contenido propio: solo tiene encabezado, pie o número de página._"),
            _ => format!("_Página {p} en blanco._"),
        };
        // La nota es del conversor; la vista, que la precede, es del original.
        if page.class.needs_view() && page.view.is_none() {
            return format!(
                "{GENERATED}\n{note}\n> No se pudo generar la vista de la página {p}.\n"
            );
        }
        format!("{view}{GENERATED}\n{note}\n")
    }

    /// Primera y última página del concepto de la sección `k`, sin el título.
    fn pages(&self, k: usize) -> (usize, usize) {
        let (sec, units) = (&self.outline.sections[k], &self.ex.units);
        let range: Vec<usize> = (sec.from..=sec.to.min(units.len().saturating_sub(1)))
            .filter(|&i| Some(i) != self.outline.title_unit)
            .collect();
        let from = range.iter().map(|&i| units[i].from).min().unwrap_or(1);
        let to = range.iter().map(|&i| units[i].to).max().unwrap_or(from);
        (from, to)
    }

    /// Sustituye los enlaces a páginas: enlazan el primer concepto que contiene la página
    /// (el que la empieza, si dos la comparten); una página sin concepto deja el texto con
    /// la marca de referencia no resuelta. `root` indica si el texto va en `documento.md`.
    fn resolve_pages(&self, md: &str, root: bool) -> String {
        resolve_links(md, |page, text| {
            let page: usize = page.parse().unwrap_or(0);
            let k = (0..self.outline.sections.len()).find(|&k| {
                let (from, to) = self.pages(k);
                (from..=to).contains(&page)
            });
            match k {
                Some(k) => {
                    let file = self.outline.file(k);
                    let href = if root {
                        format!("contenido/{file}")
                    } else {
                        file
                    };
                    format!("[{text}]({href})")
                }
                None => format!("{text} {UNRESOLVED}"),
            }
        })
    }

    /// Frontmatter, cuerpo y localizadores de los bloques del concepto de la sección
    /// `k`.
    fn concept(
        &mut self,
        k: usize,
        filename: &str,
        generated: &str,
    ) -> (Fields, String, Vec<Fields>) {
        let ex = self.ex;
        let outline = self.outline;
        let sec = &outline.sections[k];
        let units = &ex.units;
        let range: Vec<usize> = (sec.from..=sec.to.min(units.len().saturating_sub(1)))
            .filter(|&i| Some(i) != outline.title_unit)
            .collect();
        let (pages_from, pages_to) = self.pages(k);
        let mut body = String::new();
        let mut spans: Vec<Span> = Vec::new();
        if sec.inferred
            && let Some(h) = sec.heading
        {
            self.inferred.push(units[h].from);
        }
        let mut idx = 0;
        while idx < range.len() {
            let i = range[idx];
            let u = &units[i];
            if Some(i) == sec.heading {
                idx += 1;
                continue;
            }
            if let Some(h) = outline.headings[i] {
                if h.inferred {
                    self.inferred.push(u.from);
                }
                self.marker(&mut body, &mut spans, i, i);
                body.push_str(&format!(
                    "{} {}\n\n",
                    outline.hashes(h.level),
                    escape_inline(&para_text(u).unwrap_or_default())
                ));
                idx += 1;
                continue;
            }
            match &u.kind {
                Kind::Para(p) if p.marker.is_some() => {
                    // Una lista contigua lleva un solo marcador.
                    let mut j = idx;
                    while j + 1 < range.len()
                        && outline.headings[range[j + 1]].is_none()
                        && matches!(&units[range[j + 1]].kind, Kind::Para(q) if q.marker.is_some())
                    {
                        j += 1;
                    }
                    self.marker(&mut body, &mut spans, i, range[j]);
                    for &x in &range[idx..=j] {
                        let Kind::Para(q) = &units[x].kind else {
                            continue;
                        };
                        let label = q.marker.as_deref().unwrap_or("-");
                        let numbered = label.len() <= 4
                            && label.ends_with(['.', ')'])
                            && label[..label.len() - 1].chars().all(|c| c.is_ascii_digit())
                            && label.len() > 1;
                        let text = runs_md(&q.runs());
                        if numbered {
                            body.push_str(&format!("{label} {text}\n"));
                        } else if label.chars().count() == 1 {
                            body.push_str(&format!("- {text}\n"));
                        } else {
                            body.push_str(&format!("- {} {text}\n", escape_inline(label)));
                        }
                    }
                    body.push('\n');
                    idx = j + 1;
                    continue;
                }
                Kind::Para(p) if p.mono => {
                    self.marker(&mut body, &mut spans, i, i);
                    // La sangría de cada línea se reconstruye con espacios del ancho de
                    // un carácter monoespaciado.
                    let left = p.lines.iter().map(|l| l.x0).fold(f32::MAX, f32::min);
                    let mut code = String::new();
                    for l in &p.lines {
                        let position = l.code.unwrap_or(layout::CodePosition {
                            indent: ((l.x0 - left) / (0.6 * l.size)).round().max(0.0) as usize,
                            blank_lines: 0,
                            wrapped: false,
                        });
                        if position.wrapped && !code.is_empty() {
                            code.push(' ');
                        } else {
                            if !code.is_empty() {
                                code.push('\n');
                            }
                            code.extend(std::iter::repeat_n('\n', position.blank_lines.min(8)));
                            code.extend(std::iter::repeat_n(' ', position.indent.min(256)));
                        }
                        code.push_str(&l.text());
                    }
                    let fence = if code.contains("```") { "~~~~" } else { "```" };
                    body.push_str(&format!("{fence}\n{code}\n{fence}\n\n"));
                }
                Kind::Para(p) => {
                    self.marker(&mut body, &mut spans, i, i);
                    body.push_str(&escape_line_start(&runs_md(&p.runs())));
                    body.push_str("\n\n");
                }
                Kind::Table(rows) => {
                    self.marker(&mut body, &mut spans, i, i);
                    let cells: Vec<Vec<String>> = rows
                        .iter()
                        .map(|r| {
                            r.iter()
                                .map(|c| escape_inline(c).replace('|', "\\|"))
                                .collect()
                        })
                        .collect();
                    body.push_str(&table_markdown(&cells));
                    body.push('\n');
                }
                Kind::Image(path) => {
                    self.marker(&mut body, &mut spans, i, i);
                    body.push_str(&format!("![Imagen de la página {}](../{path})\n", u.from));
                    // La nota sobre el texto reconocido en la imagen va con ella; el
                    // texto, en el bloque siguiente, con su propio marcador.
                    if let Some(Kind::ImageText(t)) = units.get(i + 1).map(|n| &n.kind) {
                        let mut note = format!(
                            "> El texto que sigue se reconoció en esta imagen con OCR local (confianza media {}) y su exactitud no se ha verificado; la imagen es la referencia.",
                            percent(t.confidence)
                        );
                        if t.low_lines > 0 {
                            note.push_str(&format!(
                                " Se descartaron {} línea(s) de confianza baja.",
                                t.low_lines
                            ));
                        }
                        body.push_str(&format!("{GENERATED}\n{note}\n"));
                    }
                    body.push('\n');
                }
                Kind::ImageText(t) => {
                    self.marker(&mut body, &mut spans, i, i);
                    let lines: Vec<String> = t
                        .lines
                        .iter()
                        .map(|l| escape_line_start(&escape_inline(l)))
                        .collect();
                    body.push_str(&lines.join("\n"));
                    body.push_str("\n\n");
                }
                Kind::PageNote(p) => {
                    self.marker(&mut body, &mut spans, i, i);
                    body.push_str(&self.page_note(*p));
                    body.push('\n');
                }
                Kind::Rotated(t) => {
                    self.marker(&mut body, &mut spans, i, i);
                    body.push_str(&format!("_Texto girado:_ {}\n\n", escape_inline(t)));
                }
                Kind::View(p) => {
                    self.marker(&mut body, &mut spans, i, i);
                    if let Some(path) = &ex.pages[*p - 1].view {
                        body.push_str(&format!("![Vista de la página {p}](../{path})\n\n"));
                        body.push_str(&generated_note("> Vista del original: conserva diagramas, relaciones espaciales y controles del formulario.\n\n"));
                    }
                }
            }
            idx += 1;
        }
        let first = range
            .iter()
            .filter(|&&i| outline.headings[i].is_none())
            .find_map(|&i| {
                para_text(&units[i])
                    .filter(|t| t.chars().filter(|c| c.is_alphabetic()).count() >= 3)
            });
        let mut description = match (outline.split, sec.preamble) {
            (None, _) => format!("Texto completo de {filename}."),
            (Some(_), true) => format!("Inicio de {filename}, antes de la primera sección."),
            (Some(_), false) => format!("Sección {} de {filename}: {}.", k + 1, sec.title),
        };
        if let Some(line) = first {
            description.push(' ');
            description.push_str(&truncate_chars(&line, 160));
        }
        // Páginas escaneadas de las que procede texto del concepto y páginas cuya nota
        // (con la vista) está en él: un concepto con texto de OCR cuya nota quedó en otro
        // concepto lo señala bajo su título.
        let mut noted: Vec<usize> = Vec::new();
        let mut transcribed: Vec<usize> = Vec::new();
        for &i in &range {
            match units[i].kind {
                Kind::PageNote(p) => noted.push(p),
                _ => transcribed.extend(
                    (units[i].from..=units[i].to).filter(|&p| ex.pages[p - 1].class.unverified()),
                ),
            }
        }
        transcribed.sort();
        transcribed.dedup();
        let elsewhere: Vec<usize> = transcribed
            .iter()
            .copied()
            .filter(|p| !noted.contains(p))
            .collect();
        let ocr_note = self.ocr_note(&transcribed, &elsewhere);
        // Un concepto con texto de OCR (de un escaneo o de una imagen) es un borrador.
        let draft = !transcribed.is_empty()
            || noted.iter().any(|&p| ex.pages[p - 1].class.unverified())
            || range
                .iter()
                .any(|&i| matches!(units[i].kind, Kind::ImageText(_)));
        let source_spans = vec![pages_span("seccion", pages_from, pages_to)];
        let kind = if outline.split.is_some() {
            "Source Section"
        } else {
            "Source Text"
        };
        let fields = concept_fields(Format::Pdf, kind, &sec.title, &description, generated)
            .with("source_spans", source_spans)
            .flag("title_inferred", sec.inferred)
            .with_opt("status", draft.then_some("draft"));
        let mut out = String::new();
        out.push_str(&format!("# {}\n\n", escape_inline(&sec.title)));
        if sec.inferred {
            out.push_str(&generated_note("> Encabezado inferido por su formato tipográfico: el PDF no lo marca como encabezado.\n\n"));
        }
        if let Some(note) = ocr_note {
            out.push_str(&generated_note(&note));
        }
        if body.is_empty() {
            out.push_str(&generated_note("Sin texto extraído.\n"));
        } else {
            out.push_str(&body);
        }
        (fields, out, spans.iter().map(Span::fields).collect())
    }
}

/// Porcentaje entero, como «93 %».
fn percent(x: f32) -> String {
    format!("{} %", (x * 100.0).round() as i64)
}

/// Tramo de procedencia de unas páginas físicas.
/// Localizador de un bloque: páginas y caja en cada una, en puntos con origen arriba a
/// la izquierda de la página.
struct Span {
    id: String,
    from: usize,
    to: usize,
    boxes: Vec<(usize, Rect)>,
}

impl Span {
    fn fields(&self) -> Fields {
        let boxes: Vec<Fields> = self
            .boxes
            .iter()
            .map(|(p, r)| {
                Fields::new()
                    .with("page", *p)
                    .with("x0", r.x0)
                    .with("top", r.top)
                    .with("x1", r.x1)
                    .with("bottom", r.bottom)
            })
            .collect();
        pages_span(&self.id, self.from, self.to).with("boxes", boxes)
    }
}

fn pages_span(id: &str, from: impl Into<Yaml>, to: impl Into<Yaml>) -> Fields {
    span(id, "pdf_pages").with("from", from).with("to", to)
}

/// Páginas de un tramo de unidades, para el informe.
fn pages_phrase(ns: &[usize]) -> String {
    let mut v = ns.to_vec();
    v.sort_unstable();
    v.dedup();
    units_phrase("Página", "Páginas", &v)
}

pub(crate) fn build_bundle(
    bytes: &[u8],
    filename: &str,
    source: &crate::identity::Source,
    cfg: &Config,
    attempt: &FsPath,
) -> Result<Built> {
    let started = Instant::now();
    let generated = utc_timestamp(crate::now());
    let settings = Settings::pdf(cfg);
    let mut out = BundleWriter::create(Format::Pdf, attempt, source, &settings)?;
    let mut ex = extract(bytes, cfg, out.zip())?;
    let outline = outline(&mut ex, filename);
    let n = ex.pages.len();
    let mut r = Render {
        ex: &ex,
        outline: &outline,
        inferred: Vec::new(),
    };
    let mut entries = String::new();
    let mut content_entries = String::new();
    // Conceptos con enlaces internos sin destino y cuántos tiene cada uno.
    let mut unresolved: Vec<String> = Vec::new();
    for k in 0..outline.sections.len() {
        let (fields, md, spans) = r.concept(k, filename, &generated);
        let md = r.resolve_pages(&md, false);
        let file = outline.file(k);
        let n = md.matches(UNRESOLVED).count();
        if n > 0 {
            unresolved.push(format!("contenido/{file} ({n})"));
        }
        let path = format!("contenido/{file}");
        let fields = out.block_spans(&path, fields, spans)?;
        out.concept(&path, &fields, &md)?;
        let sec = &outline.sections[k];
        entries.push_str(&index_entry(sec, &format!("contenido/{file}")));
        content_entries.push_str(&index_entry(sec, &file));
    }
    let inferred = std::mem::take(&mut r.inferred);
    // Estructura de encabezados para documento.md.
    let mut structure = String::new();
    if outline.split.is_none() {
        structure.push_str("- [Texto completo](contenido/texto.md)\n");
    }
    let min_level = outline
        .headings
        .iter()
        .flatten()
        .map(|h| h.level)
        .min()
        .unwrap_or(1);
    for (k, sec) in outline.sections.iter().enumerate() {
        if sec.preamble {
            structure.push_str(&format!("- [Inicio](contenido/{})\n", outline.file(k)));
        }
        for i in sec.from..=sec.to.min(ex.units.len().saturating_sub(1)) {
            let Some(h) = outline.headings[i] else {
                continue;
            };
            if Some(i) == outline.title_unit {
                continue;
            }
            let title = if ex.slide_export && Some(i) == sec.heading {
                sec.title.clone()
            } else {
                para_text(&ex.units[i]).unwrap_or_default()
            };
            let text = escape_line_start(&escape_inline(&title));
            let page = ex.units[i].from;
            let suffix = if h.inferred {
                format!(" · página {page} (inferido por formato)")
            } else {
                format!(" · página {page}")
            };
            match outline.split {
                Some(l) if Some(i) == sec.heading => structure.push_str(&format!(
                    "{}- [{text}](contenido/{}){suffix}\n",
                    "  ".repeat(h.level.saturating_sub(l) as usize),
                    outline.file(k)
                )),
                Some(l) => structure.push_str(&format!(
                    "{}- {text}{suffix}\n",
                    "  ".repeat(h.level.saturating_sub(l).max(1) as usize)
                )),
                None => structure.push_str(&format!(
                    "{}- {text}{suffix}\n",
                    "  ".repeat((h.level - min_level + 1) as usize)
                )),
            }
        }
    }
    // Encabezados y pies de página e imágenes de plantilla.
    let mut furniture_md = String::new();
    if !ex.furniture.is_empty() || !ex.furniture_images.is_empty() {
        furniture_md.push_str("\n## Encabezados y pies de página\n\nTexto e imágenes que se repiten en las páginas; no forman parte del flujo del documento.\n\n");
        for f in &ex.furniture {
            furniture_md.push_str(&format!(
                "- {}: {}\n",
                pages_phrase(&f.pages),
                escape_line_start(&escape_inline(&f.text))
            ));
        }
        for (path, pages) in &ex.furniture_images {
            furniture_md.push_str(&format!(
                "- {}: ![Imagen repetida]({path})\n",
                pages_phrase(pages)
            ));
        }
    }
    if !ex.navigation.is_empty() {
        furniture_md.push_str("\n## Navegación lateral del original\n\nPestañas repetidas registradas una vez con sus destinos y páginas.\n\n");
        for nav in &ex.navigation {
            let text = runs_md(&[Run {
                text: nav.text.clone(),
                bold: false,
                italic: false,
                link: nav.target.clone(),
            }]);
            furniture_md.push_str(&format!("- {}: {text}\n", pages_phrase(&nav.pages)));
        }
    }
    let labels: Vec<(usize, &String)> = ex
        .pages
        .iter()
        .enumerate()
        .filter_map(|(p, x)| x.label.as_ref().map(|l| (p + 1, l)))
        .collect();
    let page_labels = (!labels.is_empty()).then(|| {
        labels
            .iter()
            .fold(Fields::new(), |f, (p, l)| f.with(&p.to_string(), *l))
    });
    let mut doc_extra = String::new();
    if !labels.is_empty() {
        doc_extra.push_str(&format!(
            "\n## Números de página impresos\n\n{} con número visible; `page_labels` relaciona cada página física con su número impreso.\n",
            pages_phrase(&labels.iter().map(|(p, _)| *p).collect::<Vec<_>>())
        ));
    }
    if !ex.internal_labels.is_empty() {
        doc_extra.push_str("\n## Etiquetas internas del PDF\n\nEtiquetas declaradas en `/PageLabels`; no son necesariamente las impresas.\n\n");
        let shown: Vec<String> = ex
            .internal_labels
            .iter()
            .enumerate()
            .take(200)
            .map(|(p, l)| format!("{} → «{}»", p + 1, escape_inline(l)))
            .collect();
        doc_extra.push_str(&shown.join(", "));
        if ex.internal_labels.len() > 200 {
            doc_extra.push_str(&format!(" y {} más", ex.internal_labels.len() - 200));
        }
        doc_extra.push('\n');
    }
    if !ex.bookmarks.is_empty() {
        doc_extra.push_str("\n## Marcadores del PDF\n\n");
        doc_extra.push_str(if outline.from_bookmarks {
            "Esquema de navegación del original; sus entradas determinan los encabezados.\n\n"
        } else {
            "Esquema de navegación del original; no coincide con el texto de forma suficiente para determinar los encabezados.\n\n"
        });
        for b in ex.bookmarks.iter().take(200) {
            let page = b
                .page
                .map(|p| format!(" · página {}", p + 1))
                .unwrap_or_default();
            doc_extra.push_str(&format!(
                "{}- {}{page}\n",
                "  ".repeat(b.depth.min(5) as usize),
                escape_line_start(&escape_inline(&truncate_chars(&b.title, 160)))
            ));
        }
        if ex.bookmarks.len() > 200 {
            doc_extra.push_str(&format!(
                "- … y {} marcadores más\n",
                ex.bookmarks.len() - 200
            ));
        }
    }
    let mut meta = String::new();
    if let Some(a) = &ex.info.author {
        meta.push_str(&format!("- Autor: {}\n", escape_inline(a)));
    }
    if let Some(c) = &ex.info.creator {
        meta.push_str(&format!("- Aplicación de origen: {}\n", escape_inline(c)));
    }
    if let Some(p) = &ex.info.producer {
        meta.push_str(&format!("- Productor del PDF: {}\n", escape_inline(p)));
    }
    if let Some(t) = &ex.info.title
        && outline.title_source != TitleSource::Metadata
    {
        meta.push_str(&format!(
            "- Título en las propiedades: {}\n",
            escape_inline(t)
        ));
    }
    // Informe.
    let t = &ex.tally;
    let by_class = |c: Class| -> Vec<usize> {
        ex.pages
            .iter()
            .enumerate()
            .filter(|(_, x)| x.class == c)
            .map(|(p, _)| p + 1)
            .collect()
    };
    // Encabezados, pies y demás texto de documento.md, con sus enlaces resueltos.
    let furniture_md = r.resolve_pages(&furniture_md, true);
    let doc_extra = r.resolve_pages(&doc_extra, true);
    let in_document =
        furniture_md.matches(UNRESOLVED).count() + doc_extra.matches(UNRESOLVED).count();
    if in_document > 0 {
        unresolved.push(format!("documento.md ({in_document})"));
    }
    let mut issues: Vec<Issue> = restrictions_note(&ex.restrictions).into_iter().collect();
    if !unresolved.is_empty() {
        issues.push(Issue::note(format!(
            "Enlaces internos sin destino en {}; se conserva su texto con la marca {UNRESOLVED_TEXT}",
            unresolved.join(", ")
        )));
    }
    let scanned_with = |f: &dyn Fn(&Option<Ocr>) -> bool| -> Vec<usize> {
        ex.pages
            .iter()
            .enumerate()
            .filter(|(_, x)| x.class == Class::Scanned && f(&x.ocr))
            .map(|(p, _)| p + 1)
            .collect()
    };
    let scanned = scanned_with(&|o| o.is_none());
    if !scanned.is_empty() {
        issues.push(Issue::loss(format!(
            "{}: escaneada sin capa de texto; se adjunta su vista y no se aplicó OCR",
            pages_phrase(&scanned)
        )));
    }
    let skipped = scanned_with(&|o| *o == Some(Ocr::Skipped(Budget::Pages)));
    if !skipped.is_empty() {
        issues.push(Issue::loss(format!(
            "{}: escaneada sin capa de texto; no se aplicó OCR porque el documento supera el límite de páginas con OCR (OKF_OCR_MAX_PAGES); se adjunta su vista",
            pages_phrase(&skipped)
        )));
    }
    let late = scanned_with(&|o| *o == Some(Ocr::Skipped(Budget::Time)));
    if !late.is_empty() {
        issues.push(Issue::loss(format!(
            "{}: escaneada sin capa de texto; no se aplicó OCR porque se agotó el tiempo reservado al OCR (dos tercios de OKF_CONVERSION_TIMEOUT_S); se adjunta su vista",
            pages_phrase(&late)
        )));
    }
    let empty = scanned_with(&|o| *o == Some(Ocr::Empty));
    if !empty.is_empty() {
        issues.push(Issue::loss(format!(
            "{}: escaneada sin capa de texto; el OCR no reconoció texto; se adjunta su vista",
            pages_phrase(&empty)
        )));
    }
    let mut failures: Vec<(String, Vec<usize>)> = Vec::new();
    for (p, page) in ex.pages.iter().enumerate() {
        if let (Class::Scanned, Some(Ocr::Failed(e))) = (page.class, &page.ocr) {
            match failures.iter_mut().find(|(m, _)| m == e) {
                Some((_, v)) => v.push(p + 1),
                None => failures.push((e.clone(), vec![p + 1])),
            }
        }
    }
    for (e, pages) in failures {
        issues.push(Issue::loss(format!(
            "{}: escaneada sin capa de texto; el OCR falló ({}); se adjunta su vista",
            pages_phrase(&pages),
            e
        )));
    }
    // Páginas con OCR del servicio: con confianza media suficiente, una observación;
    // con confianza baja, una incidencia.
    let mut sure: Vec<(usize, f32)> = Vec::new();
    let mut unsure: Vec<(usize, f32)> = Vec::new();
    for (p, page) in ex.pages.iter().enumerate() {
        if let Some(Ocr::Done { confidence, .. }) = page.ocr {
            if confidence < ocr::LOW_CONFIDENCE {
                unsure.push((p + 1, confidence));
            } else {
                sure.push((p + 1, confidence));
            }
        }
    }
    let ocr_phrase = |v: &[(usize, f32)]| {
        let pages: Vec<usize> = v.iter().map(|x| x.0).collect();
        let (low, high) = v
            .iter()
            .fold((f32::MAX, f32::MIN), |(a, b), x| (a.min(x.1), b.max(x.1)));
        let range = if percent(low) == percent(high) {
            percent(low)
        } else {
            format!("entre {} y {}", percent(low), percent(high))
        };
        (pages_phrase(&pages), range)
    };
    if !unsure.is_empty() {
        let (pages, range) = ocr_phrase(&unsure);
        issues.push(Issue::loss(format!(
            "{pages}: escaneada sin capa de texto; texto obtenido con OCR local con confianza baja (media {range}); revísese con la vista adjunta"
        )));
    }
    if !sure.is_empty() {
        let (pages, range) = ocr_phrase(&sure);
        issues.push(Issue::note(format!(
            "{pages}: escaneada sin capa de texto; texto obtenido con OCR local (confianza media {range}), sin verificar; se adjunta la vista"
        )));
    }
    // OCR de las imágenes de contenido (plan 4, Q1): texto añadido sin verificar. Una
    // imagen sin OCR no es una pérdida: su contenido sigue en la imagen adjunta.
    let mut read_images: Vec<(usize, f32)> = Vec::new();
    let mut skipped_images: Vec<(usize, Budget)> = Vec::new();
    let mut failed_images: Vec<(String, Vec<usize>)> = Vec::new();
    for (p, page) in ex.pages.iter().enumerate() {
        let mut keys: Vec<&usize> = page.image_ocr.keys().collect();
        keys.sort();
        for k in keys {
            match &page.image_ocr[k] {
                ImageOcr::Done(t) => read_images.push((p + 1, t.confidence)),
                ImageOcr::Empty => {}
                ImageOcr::Skipped(b) => skipped_images.push((p + 1, *b)),
                ImageOcr::Failed(e) => match failed_images.iter_mut().find(|(m, _)| m == e) {
                    Some((_, v)) => v.push(p + 1),
                    None => failed_images.push((e.clone(), vec![p + 1])),
                },
            }
        }
    }
    if !read_images.is_empty() {
        let (pages, range) = ocr_phrase(&read_images);
        issues.push(Issue::note(format!(
            "{pages}: {} imagen(es) de contenido con texto reconocido con OCR local (confianza media {range}), escrito debajo de cada imagen sin verificar",
            read_images.len()
        )));
    }
    for (budget, why) in [
        (
            Budget::Images,
            "el documento supera el límite de imágenes con OCR (OKF_OCR_MAX_IMAGES)",
        ),
        (Budget::Time, "se agotó el tiempo reservado al OCR"),
    ] {
        let pages: Vec<usize> = skipped_images
            .iter()
            .filter(|x| x.1 == budget)
            .map(|x| x.0)
            .collect();
        if !pages.is_empty() {
            issues.push(Issue::note(format!(
                "{}: {} imagen(es) de contenido sin OCR porque {why}; se adjuntan sin transcribir",
                pages_phrase(&pages),
                pages.len()
            )));
        }
    }
    for (e, pages) in failed_images {
        issues.push(Issue::note(format!(
            "{}: falló el OCR de {} imagen(es) de contenido ({e}); se adjuntan sin transcribir",
            pages_phrase(&pages),
            pages.len()
        )));
    }
    if !t.views_failed.is_empty() {
        issues.push(Issue::loss(format!(
            "{}: no se pudo generar la vista de una página sin texto transcribible",
            pages_phrase(&t.views_failed)
        )));
    }
    if !t.broken.is_empty() {
        issues.push(Issue::loss(format!(
            "{}: imagen que no se pudo decodificar ni adjuntar",
            pages_phrase(&t.broken)
        )));
    }
    if !t.oversized.is_empty() {
        issues.push(Issue::loss(format!(
            "{}: imagen no adjuntada porque supera el límite de píxeles (OKF_MAX_IMAGE_PIXELS)",
            pages_phrase(&t.oversized)
        )));
    }
    if !t.unreadable.is_empty() {
        issues.push(Issue::loss(format!(
            "{}: caracteres sin correspondencia Unicode (fuente sin tabla ToUnicode), escritos como «\u{FFFD}»",
            pages_phrase(&t.unreadable)
        )));
    }
    let ocr = by_class(Class::ScannedOcr);
    if !t.ocr_code.is_empty() {
        let mut pages = t.ocr_code.clone();
        pages.sort_unstable();
        pages.dedup();
        issues.push(Issue::note(format!("{} listado(s) OCR numerados en paneles coloreados, conservados en cercas con su numeración y sangría medida en la vista ({}); los caracteres OCR no se corrigen y no se garantiza código ejecutable", t.ocr_code.len(), pages_phrase(&pages))));
    }
    if !ocr.is_empty() {
        issues.push(Issue::note(format!(
            "{}: escaneo con una capa de texto de OCR previo; se conserva ese texto sin verificar y se adjunta la vista",
            pages_phrase(&ocr)
        )));
    }
    let visual = by_class(Class::Visual);
    if !visual.is_empty() {
        issues.push(Issue::note(format!(
            "{}: sin texto, con contenido gráfico; se adjunta su vista",
            pages_phrase(&visual)
        )));
    }
    let mixed = by_class(Class::Mixed);
    if !mixed.is_empty() {
        issues.push(Issue::note(format!(
            "{}: texto con imágenes grandes; no se aplica OCR de página: se conserva su texto digital y sus imágenes se tratan como las demás imágenes de contenido",
            pages_phrase(&mixed)
        )));
    }
    let blank = by_class(Class::Blank);
    if !blank.is_empty() {
        issues.push(Issue::note(format!(
            "{}: en blanco o solo con encabezado, pie o número de página",
            pages_phrase(&blank)
        )));
    }
    let multi: Vec<usize> = ex
        .pages
        .iter()
        .enumerate()
        .filter(|(_, x)| x.columns)
        .map(|(p, _)| p + 1)
        .collect();
    if !multi.is_empty() {
        issues.push(Issue::note(format!(
            "{}: varias columnas; el orden de lectura se infiere de la disposición (columna por columna, de izquierda a derecha)",
            pages_phrase(&multi)
        )));
    }
    if !t.continued.is_empty() {
        let crossings: Vec<String> = t
            .continued
            .iter()
            .take(30)
            .map(|(a, b)| {
                if a == b {
                    format!("{a}")
                } else {
                    format!("{a}→{b}")
                }
            })
            .collect();
        issues.push(Issue::note(format!(
            "{} párrafo(s) unidos con su continuación en otra columna o página (la frase sigue en minúscula con el mismo formato): páginas {}",
            t.continued.len(),
            crossings.join(", ")
        )));
    }
    if t.dehyphenated > 0 {
        issues.push(Issue::note(format!(
            "{} palabra(s) partidas con guion al final de línea, unidas sin el guion",
            t.dehyphenated
        )));
    }
    if !t.tables.is_empty() {
        issues.push(Issue::note(format!(
            "{}: tabla reconstruida por la alineación de sus celdas; puede no coincidir con las líneas de la tabla original",
            pages_phrase(&t.tables)
        )));
    }
    if !t.code_continued.is_empty() {
        let mut pages = t.code_continued.clone();
        pages.sort_unstable();
        pages.dedup();
        issues.push(Issue::note(format!("{}: listados de código continuados entre páginas, con sangría relativa al margen de cada página; las anotaciones y los encabezados de margen se conservan fuera del bloque", pages_phrase(&pages))));
    }
    if !t.code_wrapped.is_empty() {
        let mut pages = t.code_wrapped.clone();
        pages.sort_unstable();
        pages.dedup();
        issues.push(Issue::note(format!("{}: líneas de un literal simple de código reunidas al detectar una continuación editorial con marcador o sangría fuera de la cuadrícula de cuatro columnas; conviene revisar el listado", pages_phrase(&pages))));
    }
    if !t.variable_furniture.is_empty() {
        issues.push(Issue::note(format!(
            "{}: cabeceras o pies variables separados por su alineación con un folio confirmado y su posición tipográfica recurrente; textos y páginas registrados en documento.md",
            pages_phrase(&t.variable_furniture)
        )));
    }
    if !t.margin_headings.is_empty() {
        issues.push(Issue::note(format!(
            "{}: numeración lateral reunida con el título alineado antes de ordenar columnas; coincidencia completa con el marcador en su página de destino",
            pages_phrase(&t.margin_headings)
        )));
    }
    if !t.rotated.is_empty() {
        issues.push(Issue::note(format!(
            "{}: texto girado, escrito al final del contenido de su página",
            pages_phrase(&t.rotated)
        )));
    }
    if !inferred.is_empty() {
        issues.push(Issue::note(format!(
            "{}: encabezado inferido por su tamaño de letra (mayor que el texto corriente); el nivel sale del tamaño",
            pages_phrase(&inferred)
        )));
    }
    if outline.from_bookmarks {
        if t.bookmark_fragments > 0 {
            issues.push(Issue::note(format!("{} fragmento(s) consecutivos de marcadores reunidos con el título completo de su párrafo y página", t.bookmark_fragments)));
        }
        if t.bookmark_symbols > 0 {
            issues.push(Issue::note(format!("{} título(s) con posición de asteriscos recuperada del marcador confirmado en su página, sin cambiar letras ni el número de símbolos",t.bookmark_symbols)));
        }
        issues.push(Issue::note(format!(
            "Encabezados tomados de los marcadores del PDF ({} de {} encontrados en el texto)",
            ex.bookmarks.len() + t.bookmark_fragments - outline.unmatched_bookmarks,
            ex.bookmarks.len() + t.bookmark_fragments
        )));
    }
    if outline.by_page {
        issues.push(Issue::note(format!("Exportación de diapositivas reconocida por sus marcadores: {} concepto(s), uno por página física; los prefijos del exportador no forman parte del título impreso",outline.sections.len())));
        issues.push(Issue::note("Tablas delimitadas por reglas dibujadas; las vistas adjuntas conservan diagramas vectoriales y controles del original".into()));
    }
    if !ex.navigation.is_empty() {
        issues.push(Issue::note(format!("{} texto(s) de navegación lateral registrados con sus destinos y páginas en documento.md, fuera del flujo de contenido",ex.navigation.len())));
    }
    if !ex.furniture.is_empty() || !ex.furniture_images.is_empty() {
        issues.push(Issue::note(format!(
            "Encabezados y pies de página registrados una vez en documento.md: {} texto(s) y {} imagen(es) repetidas",
            ex.furniture.len(),
            ex.furniture_images.len()
        )));
    }
    if !labels.is_empty() {
        issues.push(Issue::note(format!(
            "Números de página impresos detectados en {} página(s) y registrados en `page_labels`",
            labels.len()
        )));
    }
    if !ex.internal_labels.is_empty() {
        issues.push(Issue::note(
            "El PDF declara etiquetas internas (/PageLabels), listadas en documento.md; no sustituyen a los números impresos".into(),
        ));
    }
    if t.decorative > 0 {
        issues.push(Issue::note(format!(
            "{} imagen(es) de menos del 1 % de la página consideradas decorativas; no se adjuntan",
            t.decorative
        )));
    }
    issues.push(title_note(
        outline.title_source,
        &outline.title,
        "del primer encabezado de la primera página, único de su nivel y de rango superior a los demás",
    ));
    // Cobertura: tramos consecutivos de páginas con la misma clase y el mismo concepto.
    let mut concept_of = vec![String::new(); n];
    for (k, sec) in outline.sections.iter().enumerate() {
        for i in sec.from..=sec.to.min(ex.units.len().saturating_sub(1)) {
            let u = &ex.units[i];
            for p in u.from..=u.to {
                let file = outline.file(k);
                let c = &mut concept_of[p - 1];
                if !c.split(", ").any(|x| x == file) {
                    if !c.is_empty() {
                        c.push_str(", ");
                    }
                    c.push_str(&file);
                }
            }
        }
    }
    if let Some(t) = outline.title_unit {
        let c = &mut concept_of[ex.units[t].from - 1];
        if c.is_empty() {
            c.push_str("documento.md");
        }
    }
    let mut coverage = String::from("| Páginas | Clase | Conceptos |\n| --- | --- | --- |\n");
    let mut p = 0;
    while p < n {
        let mut q = p;
        while q + 1 < n
            && ex.pages[q + 1].class == ex.pages[p].class
            && concept_of[q + 1] == concept_of[p]
        {
            q += 1;
        }
        let range = if p == q {
            format!("{}", p + 1)
        } else {
            format!("{}–{}", p + 1, q + 1)
        };
        coverage.push_str(&format!(
            "| {range} | {} | {} |\n",
            ex.pages[p].class.label(),
            concept_of[p]
        ));
        p = q + 1;
    }
    let count = |c: Class| by_class(c).len();
    let division = match outline.split {
        Some(l) => format!(
            "{} concepto(s), divididos por los encabezados de nivel {l}",
            outline.sections.len()
        ),
        None => "1 concepto (documento breve o sin secciones)".into(),
    };
    let headings = outline.headings.iter().flatten().count();
    let summary = [
        format!(
            "Páginas: {n} (texto digital: {}; mixtas: {}; escaneadas: {}; escaneadas con OCR previo: {}{}; solo visuales: {}; en blanco: {})",
            count(Class::Digital),
            count(Class::Mixed),
            count(Class::Scanned),
            count(Class::ScannedOcr),
            match count(Class::Ocr) {
                0 => String::new(),
                k => format!("; escaneadas con OCR del servicio: {k}"),
            },
            count(Class::Visual),
            count(Class::Blank)
        ),
        format!(
            "Unidades representadas: {} (párrafos, listas, tablas, imágenes y notas de página)",
            ex.units.len()
        ),
        format!("Conceptos: {division}"),
        format!(
            "Encabezados: {headings} ({})",
            if outline.from_bookmarks {
                "de los marcadores del PDF".to_string()
            } else {
                let inferred = outline
                    .headings
                    .iter()
                    .flatten()
                    .filter(|h| h.inferred)
                    .count();
                if outline.numbered > 0 {
                    let by_size = inferred.saturating_sub(outline.numbered + outline.formatted);
                    let mut text = format!(
                        "inferidos por tamaño de letra: {by_size}; por su numeración: {}",
                        outline.numbered
                    );
                    if outline.formatted > 0 {
                        text.push_str(&format!(
                            "; por su formato, sin número: {}",
                            outline.formatted
                        ));
                    }
                    text
                } else if outline.bold > 0 {
                    format!(
                        "inferidos por tamaño de letra: {}; por su negrita, sin número ni tamaño mayor: {}",
                        inferred.saturating_sub(outline.bold),
                        outline.bold
                    )
                } else {
                    format!("inferidos por tamaño de letra: {inferred}")
                }
            }
        ),
        format!(
            "Tablas reconstruidas: {}; imágenes adjuntas: {}; vistas de página: {}",
            t.tables.len(),
            t.images,
            ex.pages.iter().filter(|x| x.view.is_some()).count()
        ),
        format!("Duración: {} ms", started.elapsed().as_millis()),
    ];
    let coverage = format!(
        "## Cobertura de páginas\n\nToda página física figura en algún concepto; las páginas sin texto propio llevan una nota (y su vista, si tienen contenido gráfico).\n\n{coverage}\n"
    );
    // El plazo del OCR depende del tiempo de ejecución: si dejó páginas sin transcribir,
    // la misma configuración puede dar otro bundle.
    let settings = settings.time_dependent(ex.pages.iter().any(|p| {
        p.ocr == Some(Ocr::Skipped(Budget::Time))
            || p.image_ocr
                .values()
                .any(|r| matches!(r, ImageOcr::Skipped(Budget::Time)))
    }));
    let report = report(
        Format::Pdf,
        &generated,
        source,
        &issues,
        &summary,
        &coverage,
        &settings,
    );
    let mut doc_spans = vec![pages_span("documento", 1u32, n)];
    doc_spans.extend(
        outline
            .title_unit
            .map(|t| pages_span("titulo", ex.units[t].from, ex.units[t].to)),
    );
    let title_marker = if outline.title_unit.is_some() {
        "<!-- okf-source-span: titulo -->\n"
    } else {
        ""
    };
    let summary = match outline.split {
        Some(l) => format!(
            "Documento de {n} páginas, dividido en {} conceptos por sus encabezados de nivel {l}.",
            outline.sections.len()
        ),
        None => format!("Documento de {n} páginas, representado en un solo concepto."),
    };
    let meta_md = if meta.is_empty() {
        String::new()
    } else {
        format!("\n## Propiedades\n\n{meta}")
    };
    let doc_fields = document_fields(
        Format::Pdf,
        &outline.title,
        &format!("Documento fuente {filename} convertido a conceptos OKF por secciones."),
        &generated,
        source,
        &settings,
    )
    .with("source_spans", doc_spans)
    .with_opt("page_labels", page_labels);
    let doc = format!(
        "{title_marker}# {}\n\n{summary}\n\n## Estructura\n\n{structure}{meta_md}{doc_extra}{furniture_md}",
        escape_inline(&outline.title),
    );
    let doc = r.resolve_pages(&doc, true);
    let nav = Navigation {
        contents_label: "Índice de contenido",
        heading: "Secciones",
        root_entries: entries,
        contents_entries: content_entries,
    };
    out.finish(bytes, (&doc_fields, &doc), &nav, &report, &issues)
}

/// Extrae y ensambla el bundle de un PDF.
pub(crate) fn convert(
    cfg: &Config,
    bytes: &[u8],
    filename: &str,
    source: &crate::identity::Source,
    dir: &FsPath,
) -> Result<Built> {
    build_bundle(bytes, filename, source, cfg, dir)
}

/// Destinos de los enlaces Markdown que empiezan por `prefix`, en orden.
fn listed(md: &str, prefix: &str) -> Vec<String> {
    md.match_indices(prefix)
        .filter_map(|(i, _)| {
            let rest = &md[i + prefix.len()..];
            rest.find(')').map(|end| rest[..end].to_string())
        })
        .collect()
}

/// Comprobaciones PDF del bundle: los conceptos de contenido siguen el orden de las
/// páginas y las cubren todas, cada localizador cae dentro de su concepto, todo bloque
/// de un concepto de varias páginas lleva su marcador y los índices enumeran los
/// conceptos en orden.
/// Las cajas de un localizador (plan 3, I6) están en sus páginas, una por página, y
/// dentro de cada una, con medio punto de margen por el redondeo.
fn check_boxes(doc: &PdfDocument, name: &str, span: &YamlValue, (a, b): (u64, u64)) -> Result<()> {
    let Some(boxes) = span.get("boxes") else {
        return Ok(());
    };
    let id = span.get("id").and_then(YamlValue::as_str).unwrap_or("?");
    let Some(boxes) = boxes.as_sequence() else {
        bail!("{name}: boxes de {id} no es una lista")
    };
    let mut seen = HashSet::new();
    for bx in boxes {
        let page = bx.get("page").and_then(YamlValue::as_u64);
        let num = |k: &str| bx.get(k).and_then(YamlValue::as_f64);
        let (Some(page), Some(x0), Some(top), Some(x1), Some(bottom)) =
            (page, num("x0"), num("top"), num("x1"), num("bottom"))
        else {
            bail!("{name}: una caja de {id} no tiene página y coordenadas numéricas")
        };
        if !(a..=b).contains(&page) || !seen.insert(page) {
            bail!("{name}: la caja de {id} en la página {page} no corresponde a sus páginas")
        }
        let (mx0, my0, mx1, my1) = read::media_box(doc, page as usize - 1);
        let (w, h) = (f64::from(mx1 - mx0), f64::from(my1 - my0));
        let tol = 0.5;
        if !(x0 >= -tol
            && x0 <= x1
            && x1 <= w + tol
            && top >= -tol
            && top <= bottom
            && bottom <= h + tol)
        {
            bail!("{name}: la caja de {id} en la página {page} sale de la página")
        }
    }
    Ok(())
}

pub(crate) fn validate(
    z: &mut ZipArchive<fs::File>,
    names: &HashSet<String>,
    original: &[u8],
) -> Result<()> {
    let doc = read::open(original)?;
    let total = read::page_count(&doc)? as u64;
    let mut concepts: Vec<&String> = names
        .iter()
        .filter(|n| n.starts_with("contenido/") && n.ends_with(".md") && *n != "contenido/index.md")
        .collect();
    concepts.sort();
    let expected: Vec<String> = if concepts.len() == 1 && concepts[0] == "contenido/texto.md" {
        vec!["contenido/texto.md".into()]
    } else {
        (1..=concepts.len())
            .map(|k| format!("contenido/seccion-{k:03}.md"))
            .collect()
    };
    if concepts.is_empty() || concepts.iter().zip(&expected).any(|(a, b)| *a != b) {
        bail!("los conceptos de contenido no siguen la numeración esperada")
    }
    let span_range = |s: &YamlValue| -> Option<(u64, u64)> {
        (s.get("kind").and_then(YamlValue::as_str) == Some("pdf_pages")).then_some(())?;
        let a = s.get("from").and_then(YamlValue::as_u64)?;
        let b = s.get("to").and_then(YamlValue::as_u64)?;
        (a >= 1 && a <= b && b <= total).then_some((a, b))
    };
    let mut covered = vec![false; total as usize + 1];
    let mut prev: Option<(u64, u64)> = None;
    for name in &expected {
        let md = read_text(z, name)?;
        let fm = frontmatter(&md)?;
        if fm.get("source_spans").is_none() {
            bail!("{name} carece de source_spans")
        }
        let spans = concept_spans(z, names, name, &fm)?;
        let section = spans
            .iter()
            .find(|s| s.get("id").and_then(YamlValue::as_str) == Some("seccion"))
            .and_then(span_range)
            .with_context(|| {
                format!("{name} carece de un localizador pdf_pages «seccion» válido")
            })?;
        if let Some(p) = prev
            && (section.0 < p.0 || section.0 > p.1 + 1)
        {
            bail!(
                "{name} empieza en la página {} y el concepto anterior cubre {}–{}",
                section.0,
                p.0,
                p.1
            )
        }
        prev = Some(section);
        let mut ids: HashMap<String, (u64, u64)> = HashMap::new();
        for s in &spans {
            match span_range(s) {
                Some((a, b)) if a >= section.0 && b <= section.1 => {
                    if let Some(id) = s.get("id").and_then(YamlValue::as_str) {
                        ids.insert(id.to_string(), (a, b));
                    }
                    check_boxes(&doc, name, s, (a, b))?;
                }
                _ => bail!("{name} tiene un localizador de páginas fuera de su sección"),
            }
        }
        let body = md.split_once("\n---\n").map_or("", |x| x.1);
        // La primera página del concepto tiene su título o su primer bloque.
        covered[section.0 as usize] = true;
        if section.0 == section.1 {
            continue;
        }
        // Cada bloque del cuerpo, tras el título y su nota, lleva un marcador.
        let mut used = HashSet::new();
        let mut started = false;
        for chunk in markdown_blocks(body) {
            // Una nota del conversor se reconoce por lo que sigue a su marcador.
            let note = chunk.strip_prefix(GENERATED).map_or(chunk, str::trim_start);
            if !started
                && (note.starts_with("# ")
                    || note.starts_with("> ")
                    || note == "Sin texto extraído.")
            {
                continue;
            }
            started = true;
            let Some(rest) = chunk.strip_prefix("<!-- okf-source-span: ") else {
                bail!(
                    "{name} tiene un bloque sin marcador de página: «{}»",
                    truncate_chars(chunk, 60)
                )
            };
            let id = rest.split(" -->").next().unwrap_or_default();
            let Some(&(a, b)) = ids.get(id) else {
                bail!("{name} usa un marcador sin localizador: {id}")
            };
            used.insert(id.to_string());
            for p in a..=b {
                covered[p as usize] = true;
            }
        }
        if let Some(unused) = ids
            .keys()
            .find(|id| *id != "seccion" && !used.contains(*id))
        {
            bail!("{name} declara el localizador {unused} y ningún bloque lo usa")
        }
    }
    let doc_md = read_text(z, "documento.md")?;
    let docfm = frontmatter(&doc_md)?;
    let doc_spans = docfm
        .get("source_spans")
        .and_then(YamlValue::as_sequence)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let whole = doc_spans
        .iter()
        .find(|s| s.get("id").and_then(YamlValue::as_str) == Some("documento"))
        .and_then(span_range);
    if whole != Some((1, total)) {
        bail!("documento.md no localiza las {total} páginas del original")
    }
    if let Some((a, b)) = doc_spans
        .iter()
        .find(|s| s.get("id").and_then(YamlValue::as_str) == Some("titulo"))
        .and_then(span_range)
    {
        for p in a..=b {
            covered[p as usize] = true;
        }
    }
    if let Some(p) = (1..=total).find(|&p| !covered[p as usize]) {
        bail!("la página {p} no figura en ningún concepto")
    }
    if let Some(labels) = docfm.get("page_labels") {
        let map = labels
            .as_mapping()
            .context("page_labels de documento.md no es un mapa")?;
        for (k, v) in map {
            let page: u64 = k
                .as_str()
                .and_then(|s| s.parse().ok())
                .context("page_labels tiene una clave que no es una página física")?;
            if page == 0 || page > total || v.as_str().is_none_or(|s| s.trim().is_empty()) {
                bail!("page_labels tiene una entrada inválida para la página {page}")
            }
        }
    }
    let files: Vec<String> = expected
        .iter()
        .map(|e| e.trim_start_matches("contenido/").to_string())
        .collect();
    let root = listed(&read_text(z, "index.md")?, "](contenido/");
    let root: Vec<String> = root.into_iter().filter(|f| f != "index.md").collect();
    let content = listed(&read_text(z, "contenido/index.md")?, "](");
    if root != files || content != files {
        bail!("un índice no enumera los conceptos en el orden del documento")
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slide_export_preserves_page_sections_navigation_ruled_cells_and_views() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("slides.pdf");
        fs::write(&path, read::synthetic_slides()).unwrap();
        let (status, md, names) = convert_with(path.to_str().unwrap(), &Config::default());
        assert_eq!(status, "complete");
        assert!(
            names.contains("assets/pagina-001.png") && names.contains("assets/pagina-002.png"),
            "{}",
            md["conversion-report.md"]
        );
        for (i, title) in [(1, "First slide"), (2, "Second slide")] {
            let text = &md[&format!("contenido/seccion-{i:03}.md")];
            assert!(text.contains(&format!("# {title}")), "{text}");
            assert!(text.contains("| One | First row continued |"), "{text}");
            assert!(!text.contains("Texto girado"));
            assert!(text.contains(&format!("Vista de la página {i}")));
        }
        assert!(md["documento.md"].contains("[Menu](contenido/seccion-002.md)"));
        assert!(
            !md.values()
                .any(|s| s.contains("referencia interna no resuelta"))
        );
        for invalid in [
            "Slideshow 1: Title",
            "Slide title",
            "Chapter 1: Title",
            "Slide 0: Title",
        ] {
            assert_eq!(slide_label(invalid), None);
        }
        assert_eq!(slide_label("Diapositiva 2: Título"), Some("Título"));
    }

    fn margin_line(text: &str, x: f32, base: f32, size: f32) -> Line {
        Line {
            x0: x,
            x1: x + text.len() as f32 * size * 0.5,
            base,
            size,
            runs: vec![Run {
                text: text.into(),
                bold: true,
                italic: false,
                link: None,
            }],
            bold: true,
            mono: false,
            code: None,
        }
    }

    #[test]
    fn wrapped_slide_title_is_taken_from_its_column_not_the_running_header() {
        let mut lines = vec![
            margin_line("An educational title", 200., 20., 8.),
            margin_line("An educational", 40., 100., 24.),
            margin_line("Other column", 300., 100., 12.),
            margin_line("title", 40., 129., 24.),
        ];
        let bookmarks = vec![Bookmark {
            title: "Slide 1: An educational title".into(),
            depth: 0,
            page: Some(0),
        }];
        let (p, rect) = take_slide_title(&mut lines, &bookmarks, 0).unwrap();
        assert_eq!(p.text(), "An educational title");
        assert_eq!(p.lines.len(), 2);
        assert_eq!(rect.x0, 40.);
        assert!(rect.bottom > 129.);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].size, 8.);
    }

    #[test]
    fn slide_bookmark_restores_spaces_only_when_the_complete_title_matches() {
        let tmp = tempfile::tempdir().unwrap();
        for (printed, expected) in [
            ("Firstslide", "First slide"),
            ("Other title", "Other title"),
        ] {
            let path = tmp.path().join("slides.pdf");
            fs::write(&path, read::synthetic_slides_with_title(printed)).unwrap();
            let (_, md, _) = convert_with(path.to_str().unwrap(), &Config::default());
            assert!(md["contenido/seccion-001.md"].contains(&format!("# {expected}\n")));
            assert!(
                md["documento.md"].contains(&format!("[{expected}](contenido/seccion-001.md)"))
            );
        }
    }

    #[test]
    fn variable_headers_need_a_confirmed_folio_and_three_page_slot() {
        let pages: Vec<_> = (0..3)
            .map(|i| PageInfo {
                width: 612.0,
                height: 792.0,
                lines: vec![
                    margin_line(&(i + 1).to_string(), 470.0, 33.0, 9.0),
                    margin_line(&format!("Sección distinta {i}"), 180.0, 32.7, 9.0),
                    margin_line("Título del cuerpo", 100.0, 65.0, 12.0),
                    margin_line("Leyenda de tabla", 100.0, 80.0, 9.0),
                    margin_line("CAPÍTULO", 100.0, 33.0, 6.36),
                    margin_line("Texto grande", 100.0, 33.0, 14.0),
                    {
                        let mut code = margin_line("código", 100.0, 33.0, 9.0);
                        code.mono = true;
                        code
                    },
                ],
                rotated: vec![],
                pictures: vec![],
                ocr_layer: false,
                ocr_glyphs: Vec::new(),
                ocr_code: Vec::new(),
                ocr: None,
                furniture: vec![],
                class: Class::Digital,
                label: None,
                view: None,
                attached: HashMap::new(),
                image_ocr: HashMap::new(),
                columns: false,
            })
            .collect();
        let numbered = HashSet::from([(0, 0), (1, 0), (2, 0)]);
        assert_eq!(
            variable_furniture(&pages, &numbered),
            HashSet::from([(0, 1), (1, 1), (2, 1), (0, 4), (1, 4), (2, 4)])
        );
        assert!(variable_furniture(&pages, &HashSet::new()).is_empty());
        assert!(variable_furniture(&pages[..2], &numbered).is_empty());
    }

    #[test]
    fn margin_numbers_join_only_the_complete_aligned_bookmark_on_its_page() {
        let original = vec![
            margin_line("2.3", 60.0, 120.0, 12.0),
            margin_line("Una sección", 100.0, 120.0, 12.0),
            margin_line("Texto del cuerpo", 100.0, 145.0, 10.0),
        ];
        let bookmarks = vec![Bookmark {
            title: "2.3 Una sección".into(),
            depth: 1,
            page: Some(4),
        }];
        let mut lines = original.clone();
        assert_eq!(join_margin_headings(&mut lines, &bookmarks, 4), 1);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text(), "2.3 Una sección");
        assert_eq!(lines[0].x0, 60.0);
        assert_eq!(lines[0].base, 120.0);
        assert_eq!(lines[0].x1, original[1].x1);
        assert_eq!(lines[1].text(), "Texto del cuerpo");
        let mut lines = original.clone();
        assert_eq!(join_margin_headings(&mut lines, &bookmarks, 3), 0);
        lines[1].base += 14.0;
        assert_eq!(join_margin_headings(&mut lines, &bookmarks, 4), 0);
        let mut lines = original.clone();
        lines[1].runs[0].text.push_str(" con texto adicional");
        assert_eq!(join_margin_headings(&mut lines, &bookmarks, 4), 0);
        let mut lines = original;
        lines[1].size = 10.0;
        assert_eq!(join_margin_headings(&mut lines, &bookmarks, 4), 0);
    }

    #[test]
    fn margin_numbers_accept_wrapped_titles_without_flattening_their_geometry() {
        let mut lines = vec![
            margin_line("2.3", 60.0, 120.0, 12.0),
            margin_line("Un título de", 100.0, 120.0, 12.0),
            margin_line("dos renglones", 100.0, 135.0, 12.0),
        ];
        let bookmarks = vec![Bookmark {
            title: "2.3 Un título de dos renglones".into(),
            depth: 1,
            page: Some(0),
        }];
        assert_eq!(join_margin_headings(&mut lines, &bookmarks, 0), 1);
        assert_eq!(lines[0].text(), "2.3 Un título de");
        assert_eq!(lines[1].base, 135.0);
    }

    #[test]
    fn appendix_margin_numbers_join_without_treating_words_as_numbering() {
        let mut lines = vec![
            margin_line("B.2.3", 50.0, 100.0, 12.0),
            margin_line("Un entorno local", 100.0, 100.0, 12.0),
        ];
        let bookmarks = vec![Bookmark {
            title: "B.2.3 Un entorno local".into(),
            depth: 2,
            page: Some(0),
        }];
        assert_eq!(join_margin_headings(&mut lines, &bookmarks, 0), 1);
        assert_eq!(lines[0].text(), "B.2.3 Un entorno local");
        for bad in ["B", "NOTE", "1..2", ".2", "B.text", "AB.2"] {
            assert!(!heading_number(bad), "{bad}");
        }
    }
    #[test]
    fn code_continues_across_margins_but_never_across_body_text() {
        let tmp = tempfile::tempdir().unwrap();
        let mut zip = ZipWriter::new(fs::File::create(tmp.path().join("units.zip")).unwrap());
        let mut ex = extract(
            &fs::read("../../examples/pdf/muestras/informe_tecnico.pdf").unwrap(),
            &Config::default(),
            &mut zip,
        )
        .unwrap();
        ex.pages[1].label = Some("2".into());
        ex.pages[1].furniture = vec![Rect {
            x0: 500.0,
            x1: 510.0,
            top: 30.0,
            bottom: 40.0,
        }];
        let unit = |text: &str, page: usize, top: f32, mono: bool, indent: usize| {
            let line = Line {
                x0: if page == 1 { 102.0 } else { 93.0 },
                x1: 300.0,
                base: top + 7.0,
                size: 8.0,
                runs: vec![Run {
                    text: text.into(),
                    bold: false,
                    italic: false,
                    link: None,
                }],
                bold: false,
                mono,
                code: mono.then_some(layout::CodePosition {
                    indent,
                    blank_lines: 0,
                    wrapped: false,
                }),
            };
            Unit {
                from: page,
                to: page,
                boxes: vec![(
                    page,
                    Rect {
                        x0: line.x0,
                        x1: line.x1,
                        top,
                        bottom: top + 10.0,
                    },
                )],
                kind: Kind::Para(Para {
                    lines: vec![line],
                    keep_hyphen: vec![],
                    join_hyphen: vec![],
                    marker: None,
                    size: 8.0,
                    bold: false,
                    mono,
                    x0: 0.0,
                }),
            }
        };
        let first = unit("def example():", 1, 710.0, true, 0);
        let mut merged = vec![
            (first.clone(), (0, layout::CODE_FLOW)),
            (
                unit("Nota lateral", 1, 730.0, false, 0),
                (0, layout::CODE_NOTE),
            ),
            (unit("Encabezado", 2, 30.0, false, 0), (1, 0)),
        ];
        let next = unit("return 1", 2, 60.0, true, 8);
        let mut tally = Tally::default();
        assert!(continue_code(
            &mut merged,
            &next,
            (1, layout::CODE_FLOW),
            &ex.pages,
            &mut tally
        ));
        assert_eq!((merged[0].0.from, merged[0].0.to), (1, 2));
        assert_eq!(merged[0].0.boxes.len(), 2);
        let Kind::Para(p) = &merged[0].0.kind else {
            panic!()
        };
        assert_eq!(p.lines[1].code.unwrap().indent, 8);
        assert_eq!(p.lines[1].x0, 93.0);
        assert_eq!(merged.len(), 3);
        assert_eq!(tally.code_continued, [1, 2]);
        let mut separated = vec![
            (first, (0, layout::CODE_FLOW)),
            (unit("Texto principal", 2, 55.0, false, 0), (1, 0)),
        ];
        assert!(!continue_code(
            &mut separated,
            &next,
            (1, layout::CODE_FLOW),
            &ex.pages,
            &mut tally
        ));
    }

    #[test]
    fn adjacent_bookmark_titles_and_displaced_asterisks_need_exact_page_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let mut zip = ZipWriter::new(fs::File::create(tmp.path().join("units.zip")).unwrap());
        let mut ex = extract(
            &fs::read("../../examples/pdf/muestras/breve.pdf").unwrap(),
            &Config::default(),
            &mut zip,
        )
        .unwrap();
        let unit = |text: &str, page: usize| Unit {
            kind: Kind::Para(Para {
                lines: vec![margin_line(text, 40., 80., 20.)],
                keep_hyphen: vec![],
                join_hyphen: vec![],
                marker: None,
                size: 20.,
                bold: true,
                mono: false,
                x0: 40.,
            }),
            from: page,
            to: page,
            boxes: vec![(
                page,
                Rect {
                    x0: 40.,
                    x1: 400.,
                    top: 60.,
                    bottom: 90.,
                },
            )],
        };
        ex.units = vec![
            unit("2 - Topic: A complete title", 1),
            unit("4 - *data and *kw*data", 2),
        ];
        ex.bookmarks = vec![
            Bookmark {
                title: "2 - Topic:".into(),
                page: Some(0),
                depth: 0,
            },
            Bookmark {
                title: "A complete title".into(),
                page: Some(0),
                depth: 0,
            },
            Bookmark {
                title: "4 - *data and **kwdata".into(),
                page: Some(1),
                depth: 0,
            },
        ];
        prepare_bookmarks(&mut ex);
        assert_eq!(ex.bookmarks.len(), 2);
        assert_eq!(ex.tally.bookmark_fragments, 1);
        assert_eq!(ex.tally.bookmark_symbols, 1);
        assert_eq!(
            para_text(&ex.units[1]).as_deref(),
            Some("4 - *data and **kwdata")
        );
        ex.bookmarks = vec![
            Bookmark {
                title: "2 - Topic:".into(),
                page: Some(0),
                depth: 0,
            },
            Bookmark {
                title: "A complete title".into(),
                page: Some(1),
                depth: 0,
            },
        ];
        prepare_bookmarks(&mut ex);
        assert_eq!(ex.bookmarks.len(), 2);
        ex.units = vec![unit("Distinct headings", 1)];
        ex.bookmarks = vec![
            Bookmark {
                title: "Distinct".into(),
                page: Some(0),
                depth: 0,
            },
            Bookmark {
                title: "headings".into(),
                page: Some(0),
                depth: 0,
            },
        ];
        prepare_bookmarks(&mut ex);
        assert_eq!(ex.bookmarks.len(), 2);
    }

    #[test]
    fn bookmark_fragments_restore_chapters_without_consuming_body_text() {
        let tmp = tempfile::tempdir().unwrap();
        let mut zip = ZipWriter::new(fs::File::create(tmp.path().join("units.zip")).unwrap());
        let mut ex = extract(
            &fs::read("../../examples/pdf/muestras/breve.pdf").unwrap(),
            &Config::default(),
            &mut zip,
        )
        .unwrap();
        let unit = |text: &str, page: usize, size: f32| {
            let line = Line {
                x0: 60.0,
                x1: 300.0,
                base: 100.0,
                size,
                runs: vec![Run {
                    text: text.into(),
                    bold: false,
                    italic: false,
                    link: None,
                }],
                bold: false,
                mono: false,
                code: None,
            };
            Unit {
                from: page,
                to: page,
                boxes: vec![(page, line.rect())],
                kind: Kind::Para(Para {
                    lines: vec![line],
                    keep_hyphen: vec![],
                    join_hyphen: vec![],
                    marker: None,
                    size,
                    bold: false,
                    mono: false,
                    x0: 60.0,
                }),
            }
        };
        ex.units = vec![
            unit("1", 1, 40.0),
            unit("Un capítulo", 1, 20.0),
            unit("1.1", 1, 12.0),
            unit("Una sección", 1, 12.0),
            unit(
                &"Contenido que no forma parte del título. ".repeat(60),
                1,
                10.0,
            ),
            unit("2", 2, 40.0),
            unit("Otro capítulo", 2, 20.0),
        ];
        ex.bookmarks = vec![
            Bookmark {
                title: "1 Un capítulo".into(),
                depth: 0,
                page: Some(0),
            },
            Bookmark {
                title: "1.1 Una sección".into(),
                depth: 1,
                page: Some(0),
            },
            Bookmark {
                title: "2 Otro capítulo".into(),
                depth: 0,
                page: Some(1),
            },
        ];
        let result = outline(&mut ex, "prueba.pdf");
        assert!(result.from_bookmarks);
        assert_eq!(result.split, Some(1));
        assert_eq!(result.sections.len(), 2);
        assert_eq!(result.sections[0].title, "1 Un capítulo");
        assert_eq!(result.sections[1].title, "2 Otro capítulo");
        assert_eq!(ex.units.len(), 4);
        assert!(para_text(&ex.units[2]).unwrap().starts_with("Contenido"));
        // Un título que solo coincide cruzando una página no se reúne.
        ex.units = vec![unit("1", 1, 40.0), unit("Un capítulo", 2, 20.0)];
        join_bookmark_fragments(&mut ex);
        assert_eq!(ex.units.len(), 2);
        // Tampoco se salta un párrafo intermedio ni se acepta solo un prefijo.
        ex.units = vec![
            unit("1", 1, 40.0),
            unit("Otra cosa", 1, 20.0),
            unit("Un capítulo", 1, 20.0),
        ];
        join_bookmark_fragments(&mut ex);
        assert_eq!(ex.units.len(), 3);
        // La columna del margen puede haber separado el número de su título. El
        // marcador identifica el texto exacto en su página; el número no se inventa.
        ex.units = vec![
            unit("1", 1, 40.0),
            unit("Texto entre la columna del margen y el título.", 1, 10.0),
            unit("Un capítulo", 1, 20.0),
            unit("2 Otro capítulo", 2, 20.0),
        ];
        ex.bookmarks.remove(1);
        let result = outline(&mut ex, "prueba.pdf");
        assert!(result.from_bookmarks);
        assert!(result.headings[2].is_some());
        assert_eq!(para_text(&ex.units[0]).as_deref(), Some("1"));
        assert_eq!(para_text(&ex.units[2]).as_deref(), Some("Un capítulo"));
    }
    use sha2::{Digest, Sha256};
    use std::io::Read;

    /// Convierte un PDF y devuelve el estado, el contenido de cada entrada Markdown y
    /// los nombres de todas las entradas del bundle.
    fn convert_example(path: &str) -> (String, HashMap<String, String>, HashSet<String>) {
        convert_with(path, &Config::default())
    }

    #[test]
    fn a_pdf_that_forbids_copying_is_converted_and_its_restrictions_declared() {
        use pdf_oxide::editor::{DocumentEditor, SaveOptions};
        use pdf_oxide::editor::{EncryptionAlgorithm, EncryptionConfig, Permissions};
        // Cifrado con contraseña de usuario vacía: se abre sin pedirla, pero sus
        // permisos prohíben copiar e imprimir.
        let plain = fs::read("../../examples/pdf/muestras/breve.pdf").unwrap();
        let mut editor = DocumentEditor::from_bytes(plain).unwrap();
        let permissions = Permissions {
            print: false,
            print_high_quality: false,
            modify: true,
            copy: false,
            annotate: true,
            fill_forms: true,
            accessibility: true,
            assemble: true,
        };
        let config = EncryptionConfig::new("", "propietario")
            .with_algorithm(EncryptionAlgorithm::Aes256)
            .with_permissions(permissions);
        let locked = editor
            .save_to_bytes_with_options(SaveOptions::with_encryption(config))
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("protegido.pdf");
        fs::write(&path, locked).unwrap();
        let (state, md, _) = convert_with(path.to_str().unwrap(), &Config::default());
        assert_eq!(state, "complete");
        let report = &md["conversion-report.md"];
        assert!(
            report.contains("El original declara restricciones: el PDF no permite copiar texto y gráficos; el PDF no permite imprimir; el conversor no las aplica"),
            "{report}"
        );
        assert!(md["contenido/texto.md"].contains("reservas"));
    }

    fn convert_with(
        path: &str,
        cfg: &Config,
    ) -> (String, HashMap<String, String>, HashSet<String>) {
        let bytes = fs::read(path).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let hash = hex(&Sha256::digest(&bytes));
        let name = path.rsplit('/').next().unwrap();
        let Built {
            path: zip,
            status: state,
            ..
        } = build_bundle(
            &bytes,
            name,
            &crate::identity::Source::new(&hash),
            cfg,
            tmp.path(),
        )
        .unwrap();
        let mut z = ZipArchive::new(fs::File::open(zip).unwrap()).unwrap();
        let mut md = HashMap::new();
        let mut names = HashSet::new();
        for i in 0..z.len() {
            let mut e = z.by_index(i).unwrap();
            let name = e.name().unwrap().into_owned();
            names.insert(name.clone());
            if name.ends_with(".md") || name.ends_with(".json") {
                let mut s = String::new();
                e.read_to_string(&mut s).unwrap();
                md.insert(name, s);
            }
        }
        (state, md, names)
    }

    fn sample(name: &str) -> (String, HashMap<String, String>, HashSet<String>) {
        convert_example(&format!("../../examples/pdf/muestras/{name}.pdf"))
    }

    #[test]
    fn images_over_the_pixel_limit_are_not_decoded_and_are_declared() {
        let cfg = Config {
            max_image_pixels: 0,
            ..Config::default()
        };
        let (state, md, names) =
            convert_with("../../examples/pdf/muestras/articulo_columnas.pdf", &cfg);
        assert_eq!(state, "partial");
        assert!(!names.contains("assets/pagina-002-imagen-01.png"));
        assert!(md["conversion-report.md"].contains(
            r"Página 2: imagen no adjuntada porque supera el límite de píxeles (OKF\_MAX\_IMAGE\_PIXELS)"
        ));
    }

    fn corpus(name: &str) -> (String, HashMap<String, String>, HashSet<String>) {
        let dir = std::env::var("OKF_PDF_CORPUS_DIR")
            .unwrap_or_else(|_| "../../examples/pdf/corpus".into());
        convert_example(&format!("{dir}/{name}.pdf"))
    }

    fn titles(md: &HashMap<String, String>) -> Vec<String> {
        let mut names: Vec<&String> = md
            .keys()
            .filter(|k| {
                k.starts_with("contenido/") && k.ends_with(".md") && *k != "contenido/index.md"
            })
            .collect();
        names.sort();
        names
            .iter()
            .map(|n| {
                frontmatter(&md[*n])
                    .unwrap()
                    .get("title")
                    .and_then(YamlValue::as_str)
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    fn labels(md: &HashMap<String, String>) -> Vec<(String, String)> {
        let fm = frontmatter(&md["documento.md"]).unwrap();
        let mut out: Vec<(String, String)> = fm
            .get("page_labels")
            .and_then(YamlValue::as_mapping)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.as_str().unwrap().into(), v.as_str().unwrap().into()))
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|(k, _)| k.parse::<u32>().unwrap());
        out
    }

    #[test]
    fn the_bundle_does_not_depend_on_the_number_of_threads() {
        // 53 páginas: varios tramos de páginas, imágenes repetidas y vistas.
        let path = "../../examples/pdf/corpus/p1.pdf";
        let read = |threads: usize| {
            let cfg = Config {
                threads,
                ..Config::default()
            };
            let bytes = fs::read(path).unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let built = build_bundle(
                &bytes,
                "p1.pdf",
                &crate::identity::Source::new(&hex(&Sha256::digest(&bytes))),
                &cfg,
                tmp.path(),
            )
            .unwrap();
            let mut z = ZipArchive::new(fs::File::open(built.path).unwrap()).unwrap();
            (0..z.len())
                .map(|i| {
                    let mut e = z.by_index(i).unwrap();
                    let mut data = Vec::new();
                    e.read_to_end(&mut data).unwrap();
                    let text = String::from_utf8_lossy(&data);
                    // Solo cambian la fecha de generación y las duraciones.
                    let stable: String = text
                        .lines()
                        .filter(|l| !l.contains("at: \"") && !l.starts_with("- Duración"))
                        .collect();
                    (
                        e.name().unwrap().into_owned(),
                        hex(&Sha256::digest(stable.as_bytes())),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(read(1), read(4));
    }

    #[test]
    fn block_spans_must_belong_to_their_concept_and_resolve_every_marker() {
        let bytes = fs::read("../../examples/pdf/muestras/breve.pdf").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let good = build_bundle(
            &bytes,
            "breve.pdf",
            &crate::identity::Source::new(&hex(&Sha256::digest(&bytes))),
            &Config::default(),
            tmp.path(),
        )
        .unwrap()
        .path;
        crate::bundle::validate_bundle(&good).unwrap();
        // Reescribe el bundle cambiando una entrada (o quitándola con `None`) y añadiendo
        // otras.
        let rewrite = |label: &str,
                       change: &dyn Fn(&str, String) -> Option<String>,
                       extra: &[(&str, &str)]| {
            let mut original = ZipArchive::new(fs::File::open(&good).unwrap()).unwrap();
            let bad = tmp.path().join(format!("{label}.zip"));
            let mut z = ZipWriter::new(fs::File::create(&bad).unwrap());
            for i in 0..original.len() {
                let mut entry = original.by_index(i).unwrap();
                let name = entry.name().unwrap().into_owned();
                let mut content = Vec::new();
                entry.read_to_end(&mut content).unwrap();
                let content = match String::from_utf8(content.clone()) {
                    Ok(text) if name.ends_with(".md") || name.ends_with(".json") => {
                        match change(&name, text) {
                            Some(t) => t.into_bytes(),
                            None => continue,
                        }
                    }
                    _ => content,
                };
                write_zip_file(&mut z, &name, &content).unwrap();
            }
            for (name, text) in extra {
                write_zip_file(&mut z, name, text.as_bytes()).unwrap();
            }
            z.finish().unwrap();
            crate::bundle::validate_bundle(&bad)
        };
        let spans = "contenido/texto.spans.json";
        type Change<'a> = &'a dyn Fn(&str, String) -> Option<String>;
        type Case<'a> = (&'a str, Change<'a>, &'a [(&'a str, &'a str)]);
        let cases: [Case; 4] = [
            // Sin su archivo, los marcadores del cuerpo no tienen localizador.
            ("sin-archivo", &|n, t| (n != spans).then_some(t), &[]),
            // El archivo nombra otro concepto.
            (
                "otro-concepto",
                &|n, t| {
                    Some(if n == spans {
                        t.replace("texto.md", "otro.md")
                    } else {
                        t
                    })
                },
                &[],
            ),
            // Un localizador del archivo ya no existe para su marcador.
            (
                "sin-localizador",
                &|n, t| {
                    Some(if n == spans {
                        t.replace("\"u-2\"", "\"u-99\"")
                    } else {
                        t
                    })
                },
                &[],
            ),
            // Un archivo de localizadores que ningún concepto declara.
            (
                "huerfano",
                &|_, t| Some(t),
                &[(
                    "contenido/otro.spans.json",
                    "{\"concept\": \"contenido/otro.md\"}",
                )],
            ),
        ];
        for (label, change, extra) in cases {
            assert!(rewrite(label, change, extra).is_err(), "{label} aceptado");
        }
    }

    #[test]
    fn brief_pdf_is_a_single_text_concept() {
        let (state, md, _) = sample("breve");
        assert_eq!(state, "complete");
        assert_eq!(titles(&md), ["Préstamo de equipos audiovisuales"]);
        let text = &md["contenido/texto.md"];
        assert!(text.contains("type: \"Source Text\""));
        assert!(
            text.contains("- Las reservas se hacen con dos días de anticipación.\n- Los daños")
        );
        // Cada bloque lleva su marcador, aunque el concepto ocupe una página; su
        // localizador, con la caja, está en el archivo de localizadores del concepto y el
        // frontmatter solo conserva el del concepto.
        assert!(text.contains("<!-- okf-source-span: u-2 -->\n"));
        assert!(text.contains("block_spans: \"/contenido/texto.spans.json\"\n"));
        assert!(!text.contains("boxes"));
        let spans = &md["contenido/texto.spans.json"];
        assert!(spans.starts_with("{\n  \"concept\": \"contenido/texto.md\",\n"));
        assert!(spans.contains(
            "{\"id\": \"u-2\", \"source_id\": \"original\", \"kind\": \"pdf_pages\", \"from\": 1, \"to\": 1, \"boxes\": [{\"page\": 1, \"x0\": "
        ));
        assert!(
            md["documento.md"]
                .contains("<!-- okf-source-span: titulo -->\n# Préstamo de equipos audiovisuales")
        );
        assert!(labels(&md).is_empty());
        assert!(md["conversion-report.md"].contains("Páginas: 1 (texto digital: 1;"));
    }

    #[test]
    fn two_column_article_keeps_reading_order_page_labels_and_continuations() {
        let (state, md, names) = sample("articulo_columnas");
        assert_eq!(state, "complete");
        assert_eq!(
            titles(&md),
            [
                "Lectura de documentos con varias columnas: un estudio con materiales artificiales",
                "Resumen",
                "1. Introducción",
                "2. Método",
                "3. Resultados",
                "4. Conclusiones",
                "Referencias"
            ]
        );
        // La portada no tiene número: las etiquetas impresas empiezan en la página 2.
        assert_eq!(
            labels(&md),
            [
                ("2".into(), "1".into()),
                ("3".into(), "2".into()),
                ("4".into(), "3".into())
            ]
        );
        let intro = &md["contenido/seccion-003.md"];
        assert!(
            intro.contains(
                "de modo que el texto conserve su sentido. El análisis de costo-beneficio"
            )
        );
        let method = &md["contenido/seccion-004.md"];
        assert!(method.contains("<!-- okf-source-span: u-8 -->\nSe prepararon veinte documentos"));
        assert!(method.contains("anotando cualquier diferencia en el orden"));
        assert!(method.contains("La conversión se consideró correcta"));
        assert!(method.contains("estimar el costo-beneficio de cada procedimiento"));
        let results = &md["contenido/seccion-005.md"];
        assert!(results.contains(
            "| Procedimiento | Correctos | Tiempo |\n| --- | --- | --- |\n| Primero | 17 | 1,2 s |"
        ));
        // Un concepto de una sola página no lleva marcadores.
        assert!(results.contains(
            "![Imagen de la página 2](../assets/pagina-002-imagen-01.png)\n\n<!-- okf-source-span: u-17 -->\n*Figura 1."
        ));
        assert!(names.contains("assets/pagina-002-imagen-01.png"));
        assert!(
            !md.iter()
                .any(|(n, t)| n.starts_with("contenido/") && t.contains("Revista de Pruebas"))
        );
        assert!(
            md["documento.md"]
                .contains("- Páginas 2–4: Revista de Pruebas Documentales · Vol. 3 · 2026")
        );
        let report = &md["conversion-report.md"];
        assert!(report.contains(
            "Encabezados tomados de los marcadores del PDF (7 de 7 encontrados en el texto)"
        ));
        assert!(report.contains("Páginas 2 y 3: varias columnas"));
        assert!(report.contains("Página 2: tabla reconstruida"));
    }

    #[test]
    fn report_without_bookmarks_infers_headings_lists_code_and_page_numbers() {
        let (state, md, _) = sample("informe_tecnico");
        assert_eq!(state, "complete");
        assert_eq!(
            titles(&md),
            [
                "Informe técnico de migración",
                "1. Contexto",
                "2. Arquitectura",
                "3. Plan de migración",
                "4. Riesgos"
            ]
        );
        assert!(md["contenido/seccion-002.md"].contains("title_inferred: true"));
        assert!(md["contenido/seccion-002.md"].contains("La migración es **importante** porque el contrato de soporte vence en marzo y *no se renovará*."));
        let arch = &md["contenido/seccion-003.md"];
        assert!(arch.contains("1. El servicio de catálogo guarda la descripción de cada producto, sus códigos y sus proveedores, y publica un mensaje cada vez que cambia un producto.\n2. El servicio"));
        assert!(arch.contains("```\nservicio: existencias\nreplicas: 2\nbase_de_datos:\n  motor: postgres\n  version: 16\n```"));
        let plan = &md["contenido/seccion-004.md"];
        assert!(plan.contains("## 3.1 Fase de preparación"));
        assert!(plan.contains(
            "- Inventario de datos y limpieza de registros duplicados.\n- Pruebas de carga"
        ));
        assert_eq!(
            labels(&md),
            [("1".into(), "1".into()), ("2".into(), "2".into())]
        );
        assert!(md["documento.md"].contains("- Páginas 1 y 2: Informe técnico — Página N de 2"));
        assert!(
            md["documento.md"]
                .contains("- 3\\.1 Fase de preparación · página 2 (inferido por formato)")
        );
        assert!(md["conversion-report.md"].contains("párrafo(s) unidos con su continuación en otra columna o página (la frase sigue en minúscula con el mismo formato): páginas 1→2"));
    }

    #[test]
    fn invisible_ocr_with_a_normal_font_keeps_text_a_view_and_draft_status() {
        for (mode, form, label, has_view) in [
            (3, None, "escaneo con capa de OCR", true),
            (3, Some("q /Im Do Q"), "escaneo con capa de OCR", true),
            (
                3,
                Some("BT /F1 1 Tf (Visible) Tj ET /Im Do"),
                "mixta (texto e imagen)",
                false,
            ),
            (0, None, "mixta (texto e imagen)", false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let input = tmp.path().join("overlay.pdf");
            fs::write(&input, read::synthetic_ocr_overlay(mode, form)).unwrap();
            let cfg = Config::default();
            let (_, md, names) = convert_with(input.to_str().unwrap(), &cfg);
            let text = &md["contenido/texto.md"];
            assert!(text.contains("Example OCR text."));
            assert_eq!(text.contains("status: \"draft\""), has_view);
            assert_eq!(names.contains("assets/pagina-001.png"), has_view);
            assert!(md["conversion-report.md"].contains(label));
            if has_view {
                assert!(text.contains("OCR"));
                assert!(md["conversion-report.md"].contains("sin verificar"));
            }
        }
    }

    #[test]
    fn page_classes_scanned_blank_visual_and_mixed_are_declared() {
        let (state, md, names) = sample("escaneado_mixto");
        assert_eq!(state, "partial");
        let text = &md["contenido/texto.md"];
        assert!(text.contains("status: \"draft\""));
        assert!(text.contains("<!-- okf-source-span: u-5 -->\n![Vista de la página 2](../assets/pagina-002.png)\n<!-- okf-generated -->\n> Página escaneada sin capa de texto"));
        assert!(text.contains(
            "<!-- okf-source-span: u-6 -->\n<!-- okf-generated -->\n_Página 3 sin contenido propio"
        ));
        assert!(text.contains("<!-- okf-source-span: u-7 -->\n![Vista de la página 4](../assets/pagina-004.png)\n<!-- okf-generated -->\n> Página sin texto con contenido gráfico"));
        assert!(text.contains("![Imagen de la página 5](../assets/pagina-005-imagen-01.png)"));
        assert!(text.contains("_Texto girado:_ Copia controlada · no imprimir"));
        for asset in [
            "assets/pagina-002.png",
            "assets/pagina-004.png",
            "assets/pagina-005-imagen-01.png",
        ] {
            assert!(names.contains(asset), "{asset}");
        }
        assert_eq!(labels(&md).len(), 4);
        assert!(md["documento.md"].contains("1 → «Exp-1», 2 → «Exp-2»"));
        let report = &md["conversion-report.md"];
        assert!(report.contains(
            "- Página 2: escaneada sin capa de texto; se adjunta su vista y no se aplicó OCR"
        ));
        assert!(report.contains("| 3 | en blanco | texto.md |"));
        assert!(report.contains("| 4 | solo visual | texto.md |"));
        assert!(report.contains("| 5 | mixta (texto e imagen) | texto.md |"));
    }

    #[test]
    fn link_runs_become_links_page_references_or_marked_text() {
        let run = |text: &str, link: Option<&str>| Run {
            text: text.into(),
            bold: false,
            italic: false,
            link: link.map(Into::into),
        };
        let md = runs_md(&[
            run("Véase ", None),
            run("el sitio", Some("https://example.org/a b")),
            run(", la ", None),
            run("tabla 2", Some(&format!("{}7", read::PAGE_LINK))),
            run(" y la ", None),
            run("figura 9", Some(UNRESOLVED_DEST)),
            run(".", None),
        ]);
        assert_eq!(
            md,
            format!(
                "Véase [el sitio](<https://example.org/a b>), la {} y la figura 9 {UNRESOLVED}.",
                pending_link("7", "tabla 2")
            )
        );
    }

    #[test]
    fn corpus_p2_two_column_article_keeps_citations_compounds_and_references() {
        let (state, md, _) = corpus("p2");
        assert_eq!(state, "complete");
        assert_eq!(titles(&md).len(), 9);
        assert_eq!(titles(&md)[2], "Introduction");
        let all: String = md
            .iter()
            .filter(|(n, _)| n.starts_with("contenido/"))
            .map(|(_, t)| t.as_str())
            .collect();
        assert!(all.contains("JAMA Network Journals \\[[7](seccion-007.md)\\], and the World Association of Medical Editors \\[[11](seccion-007.md)\\] have all issued"));
        assert!(all.contains(
            "text pulled from human-generated content, designed to build coherent responses"
        ));
        assert!(
            all.contains(
                "Unlike these previous tools, however, generative AI tools have introduced"
            )
        );
        assert!(all.contains("12. McNutt MK, Bradford M"));
        assert!(all.contains("10. Editors ICoMJ. Recommendations for the conduct, reporting, editing, and publication of scholarly work in medical journals 2025. Available from: [https://www.icmje.org/icmje-recommendations.pdf.](https://www.icmje.org/icmje-recommendations.pdf) Accessed April 4, 2025."));
        assert!(!all.contains("Chat-GPT"));
        assert_eq!(labels(&md).len(), 8);
    }

    #[test]
    fn corpus_p4_word_export_uses_bookmarks_and_keeps_every_word() {
        let (state, md, _) = corpus("p4");
        assert_eq!(state, "complete");
        // El primer concepto (la imagen bajo el título) lleva el título del documento.
        assert_eq!(
            titles(&md),
            [
                "¿Qué es un agente de inteligencia artificial?",
                "¿Qué es un agente? La pregunta que importa",
                "Cinco atributos que definen a un agente",
                "Lo que un agente NO es",
                "La arquitectura mínima de un sistema agéntico",
                "El doble paradigma",
                "El principio de agencia mínima",
                "Referencias"
            ]
        );
        let all: String = md.values().map(String::as_str).collect();
        assert!(all.contains("El harness establece las transiciones permitidas"));
        assert!(all.contains("en los gateways de API"));
        assert!(
            md["conversion-report.md"].contains(
                "primer encabezado, seguido directamente por otro de igual o mayor rango"
            )
        );
    }

    #[test]
    fn corpus_p1_slides_split_by_workshop_and_record_template_images() {
        let (state, md, _) = corpus("p1");
        assert_eq!(state, "complete");
        assert_eq!(
            titles(&md),
            vec!["COMUNICACIÓN EFECTIVA EN ENTORNOS LABORALES"; 3]
        );
        assert_eq!(labels(&md).len(), 52);
        let report = &md["conversion-report.md"];
        assert!(report.contains("| 40 | en blanco |"));
        assert!(report.contains("imagen(es) repetidas"));
        // Las duraciones de cada diapositiva no son encabezados de página.
        assert!(md["contenido/seccion-001.md"].contains("7 min"));
    }

    #[test]
    fn bold_headings_need_body_text_after_them() {
        // Todo en el tamaño del texto (10 pt, en medios puntos 20); los títulos, en negrita.
        let unit = |text: &str, bold: bool, x1: f32| {
            let mut line = margin_line(text, 50.0, 100.0, 10.0);
            line.bold = bold;
            line.runs[0].bold = bold;
            line.x1 = x1;
            Unit {
                kind: Kind::Para(layout::Para::new(line)),
                from: 1,
                to: 1,
                boxes: Vec::new(),
            }
        };
        let body = "Permission is hereby granted, free of charge, to any person obtaining a \
                    copy of this software and associated documentation files.";
        let title = |t: &str| unit(t, true, 250.0);
        let text = || unit(body, false, 500.0);
        let units = vec![
            title("Acknowledgements"),
            text(),
            title("Adobe Systems ( epubcheck )"),
            text(),
            title("Peter Ammon ( HexFiend )"),
            text(),
            // Rótulo de un diagrama: le sigue su texto en minúscula.
            title("Entrada"),
            unit(
                "lee el archivo y valida el formato del documento",
                false,
                400.0,
            ),
            // Frase en negrita que ocupa la línea entera.
            unit(
                "al usar el software, el usuario acepta los términos de",
                true,
                480.0,
            ),
            text(),
            text(),
            text(),
        ];
        assert_eq!(bold_headings(&units, 20), [0, 2, 4]);
        // Con dos no hay estructura, y si la negrita es un tercio de los párrafos o más,
        // es el texto.
        assert!(bold_headings(&units[2..], 20).is_empty());
        let mostly_bold: Vec<Unit> = (0..4)
            .flat_map(|k| [title(&format!("Section {k}")), text()])
            .collect();
        assert!(bold_headings(&mostly_bold, 20).is_empty());
        // Un título seguido de una línea corta se mide contra el ancho habitual del texto,
        // y uno en mayúsculas puede terminar en dos puntos.
        let mut short = units.clone();
        short.insert(6, unit("Copyright 2020 Apple Inc.", false, 160.0));
        short.insert(
            6,
            title("Apple Inc. and the SwiftNIO contributors ( SwiftNIO )"),
        );
        short.insert(6, text());
        short.insert(6, title("RUNTIME SUBCOMPONENTS:"));
        assert_eq!(bold_headings(&short, 20), [0, 2, 4, 6, 8]);
    }

    #[test]
    fn numbered_headings_need_a_series_and_text_between() {
        // Encabezados del tamaño del texto (10 pt, en medios puntos 20), en negrita.
        let unit = |text: &str, bold: bool| {
            let mut line = margin_line(text, 50.0, 100.0, 10.0);
            line.bold = bold;
            line.runs[0].bold = bold;
            Unit {
                kind: Kind::Para(layout::Para::new(line)),
                from: 1,
                to: 1,
                boxes: Vec::new(),
            }
        };
        let body = "Texto corriente que separa una sección de la siguiente con más de cien \
                    caracteres, como cualquier párrafo de un artículo.";
        let units = vec![
            unit("Jane Doe", true),
            unit("Abstract", true),
            unit(body, false),
            unit("1 Introduction", true),
            unit(body, false),
            unit("2 Method", true),
            unit("2.1 Data", true),
            unit(body, false),
            unit("3 Results", true),
            unit(body, false),
            unit("References", true),
            unit(body, false),
            unit("A Proofs", true),
            unit(body, false),
        ];
        let found = numbered_headings(&units, 20);
        let got: Vec<Option<(u8, bool)>> = found
            .iter()
            .map(|n| n.map(|n| (n.depth, n.companion)))
            .collect();
        assert_eq!(
            got,
            [
                None,
                Some((0, true)),
                None,
                Some((0, false)),
                None,
                Some((0, false)),
                Some((1, false)),
                None,
                Some((0, false)),
                None,
                Some((0, true)),
                None,
                Some((0, false)),
                None,
            ]
        );
        // Sin texto entre ellos, tres números seguidos son una lista, no secciones.
        let list = vec![
            unit("1 First item", true),
            unit("2 Second item", true),
            unit("3 Third item", true),
            unit(body, false),
        ];
        assert!(numbered_headings(&list, 20).iter().all(Option::is_none));
    }

    #[test]
    fn an_early_one_does_not_take_the_place_of_the_first_section() {
        let unit = |text: &str, size: f32, bold: bool| {
            let mut line = margin_line(text, 50.0, 100.0, size);
            line.bold = bold;
            line.runs[0].bold = bold;
            Unit {
                kind: Kind::Para(layout::Para::new(line)),
                from: 1,
                to: 1,
                boxes: Vec::new(),
            }
        };
        let body = "Texto corriente que separa una sección de la siguiente con más de cien \
                    caracteres, como cualquier párrafo de un artículo.";
        let units = vec![
            unit("1 Stanford University", 9.0, true),
            unit(body, 10.0, false),
            unit("1 Introduction", 10.0, true),
            unit(body, 10.0, false),
            unit("2 Method", 10.0, true),
            unit(body, 10.0, false),
            unit("Theorem", 10.0, true),
            unit(body, 10.0, false),
            unit("3 Results", 10.0, true),
            unit(body, 10.0, false),
            unit("Algorithm 1", 10.0, true),
            unit(body, 10.0, false),
        ];
        let found = numbered_headings(&units, 20);
        let got: Vec<bool> = found.iter().map(Option::is_some).collect();
        assert_eq!(
            got,
            [
                false, false, true, false, true, false, false, false, true, false, false, false
            ]
        );
    }

    #[test]
    fn section_numbers_by_scheme() {
        use SectionNumber::*;
        let decimal = |values: &[u32], letter| Decimal {
            values: values.to_vec(),
            letter,
        };
        assert_eq!(section_number("2"), Some(decimal(&[2], false)));
        assert_eq!(section_number("3.1."), Some(decimal(&[3, 1], false)));
        assert_eq!(section_number("B.2"), Some(decimal(&[2, 2], true)));
        assert_eq!(section_number("IV."), Some(Roman(4)));
        assert_eq!(section_number("I."), Some(Roman(1)));
        assert_eq!(section_number("C)"), Some(Letter { n: 3, signed: true }));
        assert_eq!(
            section_number("V."),
            Some(Letter {
                n: 22,
                signed: true
            })
        );
        assert_eq!(
            section_number("A"),
            Some(Letter {
                n: 1,
                signed: false
            })
        );
        for token in ["2026", "1.2.3.4.5", "Fig.", "(a)", "", "0"] {
            assert_eq!(section_number(token), None, "{token}");
        }
    }

    #[test]
    fn punctuation_loses_emphasis_its_neighbours_lack() {
        let run = |text: &str, bold, italic| Run {
            text: text.into(),
            bold,
            italic,
            link: None,
        };
        let md = runs_md(&[
            run("a difference of −0", false, false),
            run(".", false, true),
            run("56 and ", false, false),
            run("Abstract", true, false),
            run("—", true, false),
            run("Retrieval", true, false),
        ]);
        assert_eq!(md, "a difference of −0.56 and **Abstract—Retrieval**");
    }

    #[test]
    fn printed_page_numbers_and_furniture_keys() {
        assert_eq!(printed_number("12"), Some(("12".into(), None)));
        assert_eq!(printed_number("xii"), Some(("xii".into(), None)));
        assert_eq!(printed_number("Page 4 of 9"), Some(("4".into(), Some(9))));
        assert_eq!(
            printed_number("Informe técnico — Página 2 de 5"),
            Some(("2".into(), Some(5)))
        );
        assert_eq!(printed_number("4 / 9"), Some(("4".into(), Some(9))));
        assert_eq!(printed_number("5 min"), None);
        assert_eq!(furniture_key("Página 3 de 3", 3), "página # de 3");
        assert_eq!(furniture_key("Vol. 3 · 2026", 4), "vol. 3 · 2026");
        assert_eq!(furniture_text("Página 2 de 2", 2), "Página N de 2");
    }

    fn ocr_config() -> Option<Config> {
        ocr::test_config()
    }

    /// Palabras de los conceptos de contenido, sin frontmatter, notas ni marcadores.
    fn content_words(md: &HashMap<String, String>) -> Vec<String> {
        let mut words = Vec::new();
        for (name, text) in md {
            if !name.starts_with("contenido/")
                || !name.ends_with(".md")
                || name.ends_with("index.md")
            {
                continue;
            }
            let body = text.splitn(3, "---").nth(2).unwrap_or_default();
            for line in body
                .lines()
                .filter(|l| !l.starts_with('>') && !l.starts_with("<!--"))
            {
                words.extend(
                    line.to_lowercase()
                        .split(|c: char| !c.is_alphanumeric())
                        .filter(|w| !w.is_empty())
                        .map(str::to_string),
                );
            }
        }
        words
    }

    #[test]
    fn server_ocr_model_reads_the_scanned_sample_with_its_own_detection() {
        let Some(cfg) = ocr::test_config_with(ocr::OcrModel::Server) else {
            return;
        };
        let (state, md, _) = convert_with("../../examples/pdf/muestras/escaneado_ocr.pdf", &cfg);
        assert_eq!(state, "complete", "{}", md["conversion-report.md"]);
        // La huella declarada es la de la detección de servidor.
        let det = std::fs::read(cfg.ocr.models_dir.join("det-server.onnx")).unwrap();
        let fm = crate::bundle::frontmatter(&md["documento.md"]).unwrap();
        assert_eq!(
            fm["conversion_settings"]["ocr"]["det_sha256"].as_str(),
            Some(crate::bundle::hex(&sha2::Sha256::digest(&det)).as_str())
        );
        let all: String = md
            .iter()
            .filter(|(name, _)| name.starts_with("contenido/"))
            .map(|(_, text)| text.as_str())
            .collect();
        // Las viñetas y los números de lista, que esta detección separa de su línea, no
        // forman una tabla y conservan la lista.
        assert!(!all.contains("| --- |"), "{all}");
        assert!(all.contains("1. El servicio de catálogo guarda la descripción"));
        assert!(all.contains("- Capacitación de los responsables de cada sede."));
    }

    #[test]
    fn ocr_transcribes_scanned_pages_through_the_common_layout() {
        let Some(cfg) = ocr_config() else { return };
        let (state, md, names) =
            convert_with("../../examples/pdf/muestras/escaneado_ocr.pdf", &cfg);
        assert_eq!(state, "complete");
        // Las vistas se conservan como referencia; el escaneo no se adjunta aparte.
        assert!(
            names.contains("assets/pagina-001.png") && names.contains("assets/pagina-002.png"),
            "{}",
            md["conversion-report.md"]
        );
        assert!(!names.iter().any(|n| n.contains("-imagen-")));
        let report = &md["conversion-report.md"];
        assert!(
            report.contains("escaneadas con OCR del servicio: 2"),
            "{report}"
        );
        assert!(report.contains(
            "- Páginas 1 y 2: escaneada sin capa de texto; texto obtenido con OCR local (confianza media"
        ));
        assert!(
            report.contains("| 1 | escaneo con OCR del servicio |")
                && report.contains("| 2 | escaneo con OCR del servicio |"),
            "{report}"
        );
        // El texto pasa por la maquetación común: encabezados y pies repetidos,
        // números de página, encabezados inferidos, listas y secciones.
        let doc = &md["documento.md"];
        assert!(doc.contains("Informe técnico — Página N de 2"), "{doc}");
        // La configuración declara el OCR con su límite, su plazo y la huella de cada
        // modelo; el plazo no se agotó, así que la conversión es reproducible.
        let fm = crate::bundle::frontmatter(doc).unwrap();
        let ocr = &fm["conversion_settings"]["ocr"];
        assert_eq!(ocr["enabled"].as_bool(), Some(true));
        assert_eq!(ocr["max_pages"].as_u64(), Some(cfg.ocr.max_pages as u64));
        for k in ["det_sha256", "rec_sha256", "dict_sha256"] {
            assert_eq!(ocr[k].as_str().map(str::len), Some(64), "{k}");
        }
        assert!(fm.get("reproducible").is_none());
        assert!(doc.contains("Documento de prueba sin datos reales"));
        assert_eq!(labels(&md).len(), 2);
        assert!(doc.contains("1\\. Contexto"));
        let concepts: Vec<&String> = md
            .keys()
            .filter(|k| k.starts_with("contenido/seccion-") && k.ends_with(".md"))
            .collect();
        assert!(concepts.len() >= 2, "{concepts:?}");
        for c in &concepts {
            assert!(md[*c].contains("status: \"draft\""), "{c}");
        }
        let last = concepts.iter().max().unwrap();
        // Una nota por concepto, bajo su título, declara su texto OCR; las vistas quedan
        // en su posición, sin nota por página.
        let last_md = &md[*last];
        assert!(
            last_md.contains(
                "> El texto de la página 2 procede de OCR local del servicio (confianza media"
            ) && last_md.contains("La vista de la página 2 está en el concepto donde empieza."),
            "{last_md}"
        );
        let first = &md["contenido/seccion-001.md"];
        assert!(
            first.contains("procede de OCR local del servicio (confianza media"),
            "{first}"
        );
        assert!(first.contains("![Vista de la página 1](../assets/pagina-001.png)\n"));
        assert!(!first.contains("> Página escaneada sin capa de texto: el texto que sigue"));
        assert_eq!(first.matches("procede de OCR local").count(), 1);
        assert!(first.contains("lo que obliga a programarlas en fines de semana."));
        let all: String = md.values().cloned().collect();
        assert!(all.contains("1. El servicio de catálogo guarda la descripción"));
        // Casi todas las palabras del documento digital del que procede el escaneo.
        let (_, digital, _) = sample("informe_tecnico");
        let mut expected: HashMap<String, usize> = HashMap::new();
        for w in content_words(&digital) {
            *expected.entry(w).or_default() += 1;
        }
        let total: usize = expected.values().sum();
        let mut found = 0;
        for w in content_words(&md) {
            if let Some(n) = expected.get_mut(&w).filter(|n| **n > 0) {
                *n -= 1;
                found += 1;
            }
        }
        let recall = found as f32 / total as f32;
        assert!(
            recall >= 0.95,
            "palabras recuperadas: {recall:.3} de {total}"
        );
        for w in [
            "migración",
            "anonimizada",
            "reversión",
            "capacitación",
            "años",
        ] {
            assert!(all.contains(w), "{w}");
        }
    }

    #[test]
    fn ocr_respects_the_page_budget_and_declares_the_rest() {
        let Some(mut cfg) = ocr_config() else { return };
        cfg.ocr.max_pages = 1;
        let (state, md, _) = convert_with("../../examples/pdf/muestras/escaneado_ocr.pdf", &cfg);
        assert_eq!(state, "partial");
        let report = &md["conversion-report.md"];
        assert!(report.contains(
            r"- Página 2: escaneada sin capa de texto; no se aplicó OCR porque el documento supera el límite de páginas con OCR (OKF\_OCR\_MAX\_PAGES); se adjunta su vista"
        ), "{report}");
        assert!(
            report.contains("escaneadas: 1;")
                && report.contains("escaneadas con OCR del servicio: 1")
        );
        let all: String = md.values().cloned().collect();
        assert!(
            all.contains(
                "no se aplicó OCR porque el documento supera el límite de páginas con OCR."
            )
        );
    }

    #[test]
    fn ocr_reads_text_inside_content_images_and_ignores_photographs() {
        let Some(cfg) = ocr_config() else { return };
        let (state, md, _) =
            convert_with("../../examples/pdf/muestras/imagenes_con_texto.pdf", &cfg);
        assert_eq!(state, "complete");
        let text = &md["contenido/texto.md"];
        // Cada captura lleva su nota y, en el bloque siguiente, su texto; la tabla, fila a
        // fila y de izquierda a derecha.
        assert_eq!(
            text.matches("se reconoció en esta imagen con OCR local")
                .count(),
            2,
            "{text}"
        );
        assert!(
            text.contains("Procedimiento Correctos Tiempo\nPrimero 17 1,2 s\n"),
            "{text}"
        );
        assert!(text.contains("servicio: existencias"), "{text}");
        // La fotografía no añade texto ni nota.
        let photo = text.split("pagina-001-imagen-03").nth(1).unwrap();
        assert!(!photo.contains("OCR"), "{photo}");
        assert!(text.contains("status: \"draft\""));
        assert!(
            md["conversion-report.md"]
                .contains("Página 1: 2 imagen(es) de contenido con texto reconocido con OCR local")
        );
        // Sin presupuesto de imágenes no hay OCR, y el informe lo declara.
        let mut none = cfg.clone();
        none.ocr.max_images = 0;
        let (_, md, _) = convert_with("../../examples/pdf/muestras/imagenes_con_texto.pdf", &none);
        assert!(!md["contenido/texto.md"].contains("OCR local"));
        assert!(md["conversion-report.md"].contains(
            r"sin OCR porque el documento supera el límite de imágenes con OCR (OKF\_OCR\_MAX\_IMAGES)"
        ));
    }

    #[test]
    fn ocr_budget_counts_only_the_cpu_of_this_conversion() {
        // Las pruebas comparten un proceso: la CPU que otras ya consumieron no agota el
        // presupuesto del OCR de esta conversión (en la CI dejaba los escaneos sin OCR).
        let Some(mut cfg) = ocr_config() else { return };
        cfg.timeout = std::time::Duration::from_secs(3);
        // El límite de CPU sale del plazo, como en el servicio sin `OKF_MAX_CPU_S`.
        cfg.max_cpu_s = None;
        let start = cpu_time();
        let mut x = 0u64;
        while cpu_time() - start < std::time::Duration::from_millis(2500) {
            x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(7));
        }
        let (_, md, _) = convert_with("../../examples/pdf/muestras/escaneado_ocr.pdf", &cfg);
        assert!(
            md.iter().any(|(n, t)| n.starts_with("contenido/")
                && t.contains("procede de OCR local del servicio")),
            "{}",
            md["conversion-report.md"]
        );
    }

    #[test]
    fn ocr_without_text_in_the_image_keeps_the_scan_as_a_loss() {
        let Some(cfg) = ocr_config() else { return };
        let (state, md, _) = convert_with("../../examples/pdf/muestras/escaneado_mixto.pdf", &cfg);
        assert_eq!(state, "partial");
        assert!(md["conversion-report.md"].contains(
            "- Página 2: escaneada sin capa de texto; el OCR no reconoció texto; se adjunta su vista"
        ));
        assert!(
            md["contenido/texto.md"]
                .contains("> Página escaneada sin capa de texto: el OCR no reconoció texto")
        );
        // El OCR solo actúa sobre escaneos: la página mixta conserva su imagen.
        assert!(md["contenido/texto.md"].contains("![Imagen de la página 5]"));
    }

    #[test]
    fn ocr_stops_before_exhausting_the_conversion_time() {
        let mut cfg = Config::default();
        cfg.ocr.enabled = true;
        cfg.ocr.models_dir = "/nonexistent/okf-ocr".into();
        cfg.timeout = std::time::Duration::ZERO;
        let (state, md, _) = convert_with("../../examples/pdf/muestras/escaneado_ocr.pdf", &cfg);
        assert_eq!(state, "partial");
        assert!(md["conversion-report.md"].contains(
            r"- Páginas 1 y 2: escaneada sin capa de texto; no se aplicó OCR porque se agotó el tiempo reservado al OCR (dos tercios de OKF\_CONVERSION\_TIMEOUT\_S); se adjunta su vista"
        ), "{}", md["conversion-report.md"]);
        assert!(md.values().any(|t| t.contains("no se aplicó OCR porque se agotó el tiempo reservado al OCR.")));
        // El resultado depende del tiempo de ejecución: no es reproducible. Sin modelos,
        // su huella se declara «ausente».
        for f in ["documento.md", "conversion-report.md"] {
            let fm = crate::bundle::frontmatter(&md[f]).unwrap();
            assert_eq!(fm["reproducible"].as_bool(), Some(false), "{f}");
            let ocr = &fm["conversion_settings"]["ocr"];
            assert_eq!(ocr["det_sha256"].as_str(), Some("ausente"), "{f}");
        }
    }

    #[test]
    fn ocr_that_cannot_load_its_models_leaves_the_scan_as_a_view() {
        let mut cfg = Config::default();
        cfg.ocr.enabled = true;
        cfg.ocr.models_dir = "/nonexistent/okf-ocr".into();
        let (state, md, names) =
            convert_with("../../examples/pdf/muestras/escaneado_ocr.pdf", &cfg);
        assert_eq!(state, "partial");
        assert!(names.contains("assets/pagina-001.png"));
        let report = &md["conversion-report.md"];
        assert!(report.contains(
            "- Páginas 1 y 2: escaneada sin capa de texto; el OCR falló (no se pudo cargar el modelo de detección del OCR"
        ), "{report}");
        assert!(
            !report.contains("/nonexistent"),
            "el informe no expone rutas del sistema"
        );
        assert!(
            md.values()
                .any(|t| t.contains("> Página escaneada sin capa de texto: el OCR falló"))
        );
    }

    #[test]
    fn line_end_hyphens_in_addresses_and_series_are_kept() {
        // Direcciones: URL, ruta, correo o dominio a cualquier lado del corte.
        assert!(hyphen_is_part_of(
            "https://langchain-",
            "ai.github.io/langgraph/"
        ));
        assert!(hyphen_is_part_of(
            "https://openai.github.io/openai-agents-",
            "python/"
        ));
        assert!(hyphen_is_part_of("equipo-", "datos@ejemplo.org"));
        assert!(hyphen_is_part_of("langchain-", "ai.github.io"));
        // Series: la parte anterior ya lleva un guion.
        assert!(hyphen_is_part_of("if-then-", "else."));
        assert!(hyphen_is_part_of("editor-in-", "chief"));
        // Palabras partidas por sílabas: se unen.
        for (l, r) in [
            ("manipu-", "lation"),
            ("discus-", "sion."),
            ("migra-", "ción,"),
            ("(care-", "fully)"),
        ] {
            assert!(!hyphen_is_part_of(l, r), "{l}{r}");
        }
    }
}
