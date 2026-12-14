//! Motor común: forma los padres y, dentro de cada uno, los hijos (especificación del
//! segmentador, §4, pasos 5, 6 y 8).
use crate::block::{Block, Channel, Cite, Kind, tokens};
use crate::config::Caps;
use std::sync::Arc;

/// Señales de un fragmento, en el orden del contrato.
pub const FLAGS: [&str; 5] = [
    "draft",
    "title_inferred",
    "ocr",
    "visual_only",
    "view_hides_text",
];

/// Separador entre bloques de un fragmento.
const SEP: &str = "\n\n";

/// Cita sobre el texto de un fragmento.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Citation {
    pub start: usize,
    pub end: usize,
    pub cite: Arc<Cite>,
}

/// Padre o hijo formado, sin identidad.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fragment {
    pub text: String,
    pub channel: Channel,
    pub headings: Vec<String>,
    pub columns: Option<Vec<String>>,
    pub flags: Vec<&'static str>,
    pub citations: Vec<Citation>,
}

/// Padre con sus hijos, en orden.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parent {
    pub fragment: Fragment,
    pub children: Vec<Fragment>,
}

/// Bloque con su contexto de títulos y su subapartado.
#[derive(Clone, Debug)]
struct Item {
    block: Block,
    /// Títulos que encierran el bloque, de mayor a menor nivel.
    headings: Vec<String>,
    /// Subapartado al que pertenece; cada encabezado abre uno.
    sub: usize,
    /// Nivel del encabezado del subapartado; 0 antes del primero.
    level: u8,
    tokens: usize,
}

impl Item {
    fn with(&self, block: Block) -> Item {
        Item {
            tokens: tokens(&block.text),
            block,
            headings: self.headings.clone(),
            sub: self.sub,
            level: self.level,
        }
    }
    fn solo(&self) -> bool {
        matches!(self.block.kind, Kind::Table | Kind::Code | Kind::Row)
    }
}

/// Estimación aditiva de los tokens de unos bloques unidos por dos LF. Se comprueba
/// después con el texto exacto.
fn est(items: &[Item]) -> usize {
    items.iter().map(|i| i.tokens).sum::<usize>() + items.len().saturating_sub(1)
}

/// Padres e hijos de los bloques de una unidad. `title` es el título de la unidad, el
/// primero de `headings`.
pub fn segment(blocks: Vec<Block>, title: &str, caps: &Caps) -> Vec<Parent> {
    let mut stack: Vec<(u8, String)> = Vec::new();
    let mut items = Vec::new();
    let (mut sub, mut level) = (0, 0);
    // Un encabezado que introduce filas XLSX es solo contexto: cada fila es su hijo.
    let context_only: Vec<bool> = (0..blocks.len())
        .map(|i| {
            matches!(blocks[i].kind, Kind::Heading(_))
                && blocks[i + 1..]
                    .iter()
                    .find(|b| !matches!(b.kind, Kind::Heading(_)))
                    .is_some_and(|b| b.kind == Kind::Row)
        })
        .collect();
    for (i, block) in blocks.into_iter().enumerate() {
        if let Kind::Heading(l) = block.kind {
            while stack.last().is_some_and(|(x, _)| *x >= l) {
                stack.pop();
            }
            sub += 1;
            level = l;
        }
        let headings = (!title.trim().is_empty())
            .then(|| title.trim().to_owned())
            .into_iter()
            // Las notas y las notas del orador cuelgan del concepto, no del último
            // subapartado del cuerpo.
            .chain(
                stack
                    .iter()
                    .filter(|_| block.channel == Channel::Main)
                    .map(|(_, t)| t.clone()),
            )
            .collect();
        if let Kind::Heading(l) = block.kind {
            stack.push((l, block.text.clone()));
        }
        if context_only[i] {
            continue;
        }
        items.push(Item {
            tokens: tokens(&block.text),
            block,
            headings,
            sub,
            level,
        });
    }
    let mut channels: Vec<Channel> = Vec::new();
    for item in &items {
        if !channels.contains(&item.block.channel) {
            channels.push(item.block.channel);
        }
    }
    let mut out = Vec::new();
    for channel in channels {
        let items: Vec<Item> = items
            .iter()
            .filter(|i| i.block.channel == channel)
            .cloned()
            .collect();
        // Un padre nunca cruza de región: las filas de cada región se agrupan aparte.
        let mut regions: Vec<Vec<Item>> = Vec::new();
        for item in items {
            match regions.last_mut() {
                Some(last) if region(&last[0]) == region(&item) => last.push(item),
                _ => regions.push(vec![item]),
            }
        }
        for group in regions.into_iter().flat_map(|r| parents(r, caps)) {
            let children = children(&group, caps);
            let mut parent = fragment(&group);
            if group[0].block.kind == Kind::Row && !group[0].block.columns.is_empty() {
                parent.columns = Some(group[0].block.columns.clone());
            }
            out.push(Parent {
                fragment: parent,
                children: children.iter().map(|c| fragment(c)).collect(),
            });
        }
    }
    out
}

/// Región XLSX de una fila: el localizador de su primera cita.
fn region(item: &Item) -> Option<&str> {
    (item.block.kind == Kind::Row)
        .then(|| item.block.runs.first().map(|r| r.cite.span.id.as_str()))
        .flatten()
}

/// Paso 5: padres de un canal.
fn parents(items: Vec<Item>, caps: &Caps) -> Vec<Vec<Item>> {
    if items.is_empty() {
        return Vec::new();
    }
    if est(&items) <= caps.parent_max {
        return repair(vec![items], caps.parent_max);
    }
    let target = caps.parent_target();
    let mut groups: Vec<Vec<Item>> = Vec::new();
    let mut cur: Vec<Item> = Vec::new();
    let mut cur_level = u8::MAX;
    for section in runs(items) {
        let size = est(&section);
        let level = section[0].level;
        if size > caps.parent_max {
            if !cur.is_empty() {
                groups.push(std::mem::take(&mut cur));
            }
            cur_level = u8::MAX;
            groups.extend(stretches(section, caps));
            continue;
        }
        let closes = level > 0 && level < cur_level;
        if !cur.is_empty() && (est(&cur) + 1 + size > target || closes) {
            groups.push(std::mem::take(&mut cur));
            cur_level = u8::MAX;
        }
        if level > 0 {
            cur_level = cur_level.min(level);
        }
        cur.extend(section);
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    repair(groups, caps.parent_max)
}

/// Subapartados consecutivos.
fn runs(items: Vec<Item>) -> Vec<Vec<Item>> {
    let mut out: Vec<Vec<Item>> = Vec::new();
    for item in items {
        match out.last_mut() {
            Some(last) if last[0].sub == item.sub => last.push(item),
            _ => out.push(vec![item]),
        }
    }
    out
}

/// Tramos de bloques consecutivos de un subapartado que no cabe en el tope del padre. En
/// PDF el corte se adelanta al último cambio de página del tramo si deja al menos la
/// mitad del objetivo.
fn stretches(section: Vec<Item>, caps: &Caps) -> Vec<Vec<Item>> {
    let target = caps.parent_target();
    let mut parts = Vec::new();
    for item in section {
        if item.tokens > caps.parent_max {
            for block in item.block.clone().split(caps.parent_max) {
                parts.push(item.with(block));
            }
        } else {
            parts.push(item);
        }
    }
    let mut groups = Vec::new();
    let mut cur: Vec<Item> = Vec::new();
    for item in parts {
        let same_origin = cur
            .last()
            .is_some_and(|l| l.block.origin == item.block.origin);
        if !cur.is_empty() && (est(&cur) + 1 + item.tokens > target || same_origin) {
            let page_change = (1..cur.len()).rev().find(|&k| {
                let (a, b) = (cur[k - 1].block.page(), cur[k].block.page());
                a.is_some() && b.is_some() && a != b
            });
            match page_change {
                Some(k) if !same_origin && est(&cur[..k]) >= target / 2 => {
                    let tail = cur.split_off(k);
                    groups.push(std::mem::replace(&mut cur, tail));
                    if !cur.is_empty() && est(&cur) + 1 + item.tokens > target {
                        groups.push(std::mem::take(&mut cur));
                    }
                }
                _ => groups.push(std::mem::take(&mut cur)),
            }
        }
        cur.push(item);
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    groups
}

/// Paso 6: hijos de un padre.
fn children(parent: &[Item], caps: &Caps) -> Vec<Vec<Item>> {
    let target = caps.child_target();
    let mut out: Vec<Vec<Item>> = Vec::new();
    for section in runs(parent.to_vec()) {
        let mut kids: Vec<Vec<Item>> = Vec::new();
        let mut cur: Vec<Item> = Vec::new();
        for item in section {
            if item.solo() {
                if !cur.is_empty() {
                    kids.push(std::mem::take(&mut cur));
                }
                for block in item.block.clone().split(caps.child_max) {
                    kids.push(vec![item.with(block)]);
                }
                continue;
            }
            if item.tokens > caps.child_max {
                if !cur.is_empty() {
                    kids.push(std::mem::take(&mut cur));
                }
                let mut parts: Vec<Item> = item
                    .block
                    .clone()
                    .split(caps.child_max)
                    .into_iter()
                    .map(|b| item.with(b))
                    .collect();
                let last = parts.pop();
                kids.extend(parts.into_iter().map(|p| vec![p]));
                cur.extend(last);
                continue;
            }
            if !cur.is_empty() && est(&cur) + 1 + item.tokens > target {
                kids.push(std::mem::take(&mut cur));
            }
            cur.push(item);
        }
        if !cur.is_empty() {
            kids.push(cur);
        }
        // Un resto por debajo del mínimo se une al hijo anterior si caben juntos.
        if kids.len() >= 2 {
            let n = kids.len();
            let (prev, last) = (&kids[n - 2], &kids[n - 1]);
            let joinable = !prev.iter().any(Item::solo) && !last.iter().any(Item::solo);
            if joinable
                && est(last) < caps.child_min()
                && tokens(&joined(prev)) + 1 + est(last) <= caps.child_max
            {
                let last = kids.pop().unwrap_or_default();
                if let Some(prev) = kids.last_mut() {
                    prev.extend(last);
                }
            }
        }
        out.extend(kids);
    }
    repair(out, caps.child_max)
}

/// Garantiza el tope con el texto exacto: un grupo que lo supera cede sus últimos
/// bloques a un grupo nuevo.
fn repair(groups: Vec<Vec<Item>>, max: usize) -> Vec<Vec<Item>> {
    let mut out = Vec::new();
    for mut group in groups {
        let mut moved = Vec::new();
        while group.len() > 1 && tokens(&joined(&group)) > max {
            moved.insert(0, group.pop().unwrap_or_else(|| unreachable!()));
        }
        out.push(group);
        if !moved.is_empty() {
            out.extend(repair(vec![moved], max));
        }
    }
    out
}

fn joined(items: &[Item]) -> String {
    let texts: Vec<&str> = items.iter().map(|i| i.block.text.as_str()).collect();
    texts.join(SEP)
}

/// Texto y citas de un grupo de bloques.
fn fragment(items: &[Item]) -> Fragment {
    let mut text = String::new();
    let mut citations: Vec<Citation> = Vec::new();
    let mut flags: Vec<&'static str> = Vec::new();
    for (n, item) in items.iter().enumerate() {
        if n > 0 {
            text.push_str(SEP);
        }
        let base = text.len();
        text.push_str(&item.block.text);
        let first = citations.len();
        for run in &item.block.runs {
            let own = citations.len() > first;
            match citations.last_mut() {
                Some(last) if own && last.cite == run.cite => {
                    last.end = base + run.end;
                }
                _ => citations.push(Citation {
                    start: base + run.start,
                    end: base + run.end,
                    cite: run.cite.clone(),
                }),
            }
        }
        flags.extend(item.block.flags.iter().copied());
    }
    let first = &items[0];
    let columns = (first.block.continued && !first.block.columns.is_empty())
        .then(|| first.block.columns.clone());
    Fragment {
        text,
        channel: first.block.channel,
        headings: first.headings.clone(),
        columns,
        flags: FLAGS.into_iter().filter(|f| flags.contains(f)).collect(),
        citations,
    }
}

/// Paso 8: `embed_text` de un hijo. El contexto (título del documento, ruta de títulos y
/// columnas), contado con sus dos LF finales, no supera `caps.context_max()`.
pub fn embed_text(document_title: &str, child: &Fragment, caps: &Caps) -> String {
    let context = context(
        document_title,
        &child.headings,
        child.columns.as_deref(),
        caps,
    );
    if context.is_empty() {
        child.text.clone()
    } else {
        format!("{context}{SEP}{}", child.text)
    }
}

fn fits(context: &str, max: usize) -> bool {
    tokens(&format!("{context}{SEP}")) <= max
}

fn context(title: &str, headings: &[String], columns: Option<&[String]>, caps: &Caps) -> String {
    let max = caps.context_max();
    let title = title.trim();
    let headings: Vec<&str> = headings
        .iter()
        .map(|h| h.as_str())
        .filter(|h| title.is_empty() || *h != title)
        .collect();
    let columns = columns.unwrap_or_default();
    let columns_line = |k: usize| {
        if k == 0 {
            String::new()
        } else {
            format!("Columnas: {}", columns[..k].join(" | "))
        }
    };
    let lines = |with_title: bool, from: usize, cols: &str| {
        let path = headings[from..].join(" > ");
        [if with_title { title } else { "" }, path.as_str(), cols]
            .into_iter()
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let all = columns_line(columns.len());
    for with_title in [true, false] {
        for from in 0..=headings.len() {
            let c = lines(with_title, from, &all);
            if fits(&c, max) {
                return c;
            }
        }
    }
    // Sin títulos: las primeras columnas completas que quepan.
    for k in (1..columns.len()).rev() {
        let c = columns_line(k);
        if fits(&c, max) {
            return c;
        }
    }
    // Ni una columna cabe: se corta su texto (paso 7).
    let Some(first) = columns.first() else {
        return String::new();
    };
    let line = format!("Columnas: {first}");
    let mut cuts: Vec<usize> = line
        .char_indices()
        .map(|(i, _)| i)
        .filter(|&i| i > "Columnas: ".len())
        .collect();
    cuts.push(line.len());
    let spaces: Vec<usize> = cuts
        .iter()
        .copied()
        .filter(|&i| line[i..].starts_with(' ') && !line[..i].ends_with(' '))
        .collect();
    let best = |cuts: &[usize]| cuts.iter().rev().copied().find(|&i| fits(&line[..i], max));
    best(&spaces)
        .or_else(|| best(&cuts))
        .map(|i| line[..i].to_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::Run;
    use crate::block::tests::{block, cite};

    fn blk(kind: Kind, text: &str, id: &str, origin: usize) -> Block {
        let mut b = block(kind, text);
        b.runs = vec![Run {
            start: 0,
            end: text.len(),
            cite: cite(id),
        }];
        b.origin = origin;
        b
    }

    fn para(words: usize, seed: usize) -> String {
        (0..words)
            .map(|i| format!("palabra{}", (i * 7 + seed) % 97))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn check(parents: &[Parent], caps: &Caps) {
        for p in parents {
            let t = tokens(&p.fragment.text);
            assert!((1..=caps.parent_max).contains(&t), "padre de {t} tokens");
            let mut at = 0;
            for c in &p.children {
                let t = tokens(&c.text);
                assert!((1..=caps.child_max).contains(&t), "hijo de {t} tokens");
                let pos = p.fragment.text[at..]
                    .find(&c.text)
                    .expect("hijo dentro del padre")
                    + at;
                at = pos + c.text.len();
                for cit in &c.citations {
                    assert!(p.fragment.citations.iter().any(|x| x.cite == cit.cite));
                    assert!(c.text.is_char_boundary(cit.start) && c.text.is_char_boundary(cit.end));
                }
            }
        }
    }

    #[test]
    fn a_small_unit_is_one_parent_with_one_child() {
        let caps = Caps::default();
        let parents = segment(
            vec![blk(Kind::Prose, "Texto breve.", "u-2", 0)],
            "Título",
            &caps,
        );
        assert_eq!(parents.len(), 1);
        assert_eq!(parents[0].children.len(), 1);
        let child = &parents[0].children[0];
        assert_eq!(child.headings, ["Título"]);
        assert_eq!((child.citations[0].start, child.citations[0].end), (0, 12));
        assert_eq!(embed_text("Título", child, &caps), "Título\n\nTexto breve.");
        assert_eq!(embed_text("", child, &caps), "Título\n\nTexto breve.");
    }

    #[test]
    fn subsections_split_parents_and_children_never_cross_them() {
        let caps = Caps::new(512, 128).unwrap();
        let mut blocks = Vec::new();
        for s in 0..6 {
            blocks.push(blk(
                Kind::Heading(2),
                &format!("Sección {s}"),
                &format!("h{s}"),
                blocks.len(),
            ));
            for p in 0..4 {
                blocks.push(blk(
                    Kind::Prose,
                    &para(40, s * 10 + p),
                    &format!("p{s}-{p}"),
                    blocks.len(),
                ));
            }
        }
        let parents = segment(blocks, "Doc", &caps);
        assert!(parents.len() > 1);
        check(&parents, &caps);
        for p in &parents {
            assert!(p.fragment.text.starts_with("Sección"));
            for c in &p.children {
                assert!(c.text.matches("Sección").count() <= 1);
            }
        }
    }

    #[test]
    fn a_long_paragraph_and_a_long_table_split_into_children() {
        let caps = Caps::new(1024, 64).unwrap();
        let mut table = String::from("Fecha | Región | Importe");
        for i in 0..30 {
            table.push_str(&format!("\n2026-06-{:02} | Andina | {i}.75", i % 28 + 1));
        }
        let blocks = vec![
            blk(Kind::Prose, &para(150, 1), "b-1", 0),
            blk(Kind::Table, &table, "b-2", 1),
        ];
        let parents = segment(blocks, "Doc", &caps);
        check(&parents, &caps);
        let kids: Vec<&Fragment> = parents.iter().flat_map(|p| &p.children).collect();
        let tables: Vec<&&Fragment> = kids.iter().filter(|c| c.text.contains("Andina")).collect();
        assert!(tables.len() >= 3);
        assert!(tables[0].text.starts_with("Fecha") && tables[0].columns.is_none());
        for t in &tables[1..] {
            assert_eq!(
                t.columns.as_deref().unwrap(),
                ["Fecha", "Región", "Importe"]
            );
            assert!(!t.text.contains("Fecha"));
            let embed = embed_text("Doc", t, &caps);
            assert!(embed.ends_with(&t.text));
            assert!(embed.contains("Columnas: Fecha | Región | Importe"));
        }
    }

    #[test]
    fn a_block_across_two_pages_keeps_both_boxes_after_a_split() {
        let caps = Caps::new(256, 64).unwrap();
        let json = r#"{"id":"u-9","source_id":"original","kind":"pdf_pages","from":1,"to":2,"boxes":[{"page":1,"x0":72.00,"top":700.10,"x1":512.54,"bottom":770.00},{"page":2,"x0":72.00,"top":72.00,"x1":300.00,"bottom":90.50}]}"#;
        let span = Arc::new(crate::block::Span {
            id: "u-9".into(),
            json: json.into(),
            pages: Some((1, 2)),
        });
        let mut b = blk(Kind::Prose, &para(120, 3), "u-9", 0);
        b.runs[0].cite = Arc::new(Cite {
            span,
            precision: crate::block::Precision::Span,
            cell_range: None,
            cell_record: None,
        });
        let parents = segment(vec![b], "Doc", &caps);
        let kids: Vec<&Fragment> = parents.iter().flat_map(|p| &p.children).collect();
        assert!(kids.len() > 1);
        for k in kids {
            assert_eq!(k.citations.len(), 1);
            assert_eq!(k.citations[0].cite.span.json, json);
            assert_eq!(k.citations[0].cite.precision, crate::block::Precision::Span);
        }
    }

    #[test]
    fn a_long_heading_path_keeps_the_nearest_heading() {
        let caps = Caps::new(256, 64).unwrap();
        let headings: Vec<String> = (0..12)
            .map(|i| format!("Título largo número {i} de la ruta"))
            .collect();
        let child = Fragment {
            text: "Hijo.".into(),
            channel: Channel::Main,
            headings: headings.clone(),
            columns: None,
            flags: Vec::new(),
            citations: Vec::new(),
        };
        let embed = embed_text("Documento", &child, &caps);
        let context = embed.strip_suffix("\n\nHijo.").unwrap();
        assert!(tokens(&format!("{context}\n\n")) <= caps.context_max());
        assert!(context.ends_with("Título largo número 11 de la ruta"));
        assert!(!context.contains("número 0 "));
    }

    #[test]
    fn a_huge_column_is_cut() {
        let caps = Caps::default();
        let child = Fragment {
            text: "x".into(),
            channel: Channel::Main,
            headings: vec![],
            columns: Some(vec!["encabezado ".repeat(200)]),
            flags: Vec::new(),
            citations: Vec::new(),
        };
        let embed = embed_text("", &child, &caps);
        let context = embed.strip_suffix("\n\nx").unwrap();
        assert!(context.starts_with("Columnas: encabezado"));
        assert!(tokens(&format!("{context}\n\n")) <= caps.context_max());
    }
}
