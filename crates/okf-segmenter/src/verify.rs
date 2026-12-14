//! Verificador de la entrega: relee el ZIP escrito antes de autorizar su devolución
//! (especificación del segmentador, §2 y §3; arquitectura técnica, §4).
//!
//! Comprueba identidades, orden, ordinales, recuentos, la pertenencia de cada hijo a su
//! padre y su cobertura, los topes de tokens, `embed_text`, los intervalos UTF-8, que
//! cada cita resuelve a un localizador del concepto y la copia exacta del informe.
use crate::block::tokens;
use crate::config::{self, CONTRACT_VERSION, Caps, STRATEGY};
use crate::inventory::Input;
use crate::output::FILES;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::Path,
};
use zip::ZipArchive;

fn s<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("falta la cadena {key}"))
}

fn n(v: &Value, key: &str) -> Result<usize> {
    v.get(key)
        .and_then(Value::as_u64)
        .map(|x| x as usize)
        .with_context(|| format!("falta el entero {key}"))
}

fn lines(bytes: &[u8], name: &str) -> Result<Vec<Value>> {
    let text = std::str::from_utf8(bytes).with_context(|| format!("{name}: no es UTF-8"))?;
    ensure!(
        text.is_empty() || text.ends_with('\n'),
        "{name}: la última línea no termina en LF"
    );
    text.lines()
        .enumerate()
        .map(|(i, l)| {
            serde_json::from_str(l).with_context(|| format!("{name}: línea {} ilegible", i + 1))
        })
        .collect()
}

/// Citas de un registro, comprobadas sobre su `text`.
fn citations<'a>(
    record: &'a Value,
    text: &str,
    spans: &HashSet<&str>,
) -> Result<Vec<(usize, usize, &'a str)>> {
    let list = record
        .get("citations")
        .and_then(Value::as_array)
        .context("faltan las citas")?;
    ensure!(!list.is_empty(), "registro sin citas");
    let mut out = Vec::new();
    let mut last = 0;
    for c in list {
        let (a, b) = (n(c, "start_byte")?, n(c, "end_byte")?);
        ensure!(
            a < b && b <= text.len(),
            "intervalo de cita fuera del texto"
        );
        ensure!(
            text.is_char_boundary(a) && text.is_char_boundary(b),
            "intervalo de cita fuera de un límite de carácter"
        );
        ensure!(a >= last, "citas fuera del orden de aparición");
        last = a;
        let precision = s(c, "precision")?;
        ensure!(
            ["span", "unit", "cell"].contains(&precision),
            "precisión desconocida"
        );
        ensure!(
            (precision == "cell") == c.get("cell_range").is_some(),
            "cell_range sin precisión cell o al revés"
        );
        let id = s(c.get("span").context("cita sin span")?, "id")?;
        ensure!(
            spans.contains(id),
            "la cita no resuelve a un localizador del concepto"
        );
        out.push((a, b, id));
    }
    Ok(out)
}

/// Verifica la entrega de `path` frente al bundle leído y los topes.
pub fn verify(path: &Path, input: &Input, caps: &Caps, bundle_sha256: &str) -> Result<()> {
    let mut z = ZipArchive::new(fs::File::open(path)?)?;
    let names: Vec<String> = (0..z.len())
        .filter_map(|i| {
            z.name_for_index(i)
                .and_then(Result::ok)
                .map(|n| n.into_owned())
        })
        .collect();
    ensure!(
        names == FILES,
        "la entrega no tiene exactamente sus cuatro archivos"
    );
    let mut read = |name: &str| -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        z.by_name(name)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let manifest: Value = serde_json::from_slice(&read("manifest.json")?)?;
    let parents = lines(&read("parents.jsonl")?, "parents.jsonl")?;
    let chunks = lines(&read("chunks.jsonl")?, "chunks.jsonl")?;
    ensure!(
        read("conversion-report.md")? == input.report,
        "el informe no es copia exacta del de origen"
    );

    let strategy = caps.strategy_sha256();
    ensure!(
        s(&manifest, "contract_version")? == CONTRACT_VERSION,
        "contract_version"
    );
    ensure!(s(&manifest, "strategy")? == STRATEGY, "strategy");
    let params = &manifest["strategy_params"];
    ensure!(
        n(params, "parent_max_tokens")? == caps.parent_max
            && n(params, "child_max_tokens")? == caps.child_max,
        "strategy_params no declara los topes usados"
    );
    ensure!(
        s(&manifest, "strategy_sha256")? == strategy,
        "strategy_sha256"
    );
    ensure!(
        s(&manifest, "bundle_sha256")? == bundle_sha256,
        "bundle_sha256"
    );
    ensure!(
        s(&manifest, "result_id")? == config::result_id(&strategy, bundle_sha256),
        "result_id"
    );
    ensure!(
        n(&manifest, "parent_count")? == parents.len(),
        "parent_count"
    );
    ensure!(n(&manifest, "chunk_count")? == chunks.len(), "chunk_count");
    let key = manifest.get("document_key");
    let access = manifest.get("access");
    let source_status = s(&manifest, "source_status")?;

    let units = manifest["units"]
        .as_array()
        .context("faltan las unidades")?;
    ensure!(
        units.len() == input.units.len(),
        "el manifiesto no lista todas las unidades"
    );
    let mut position = HashMap::new();
    let mut uncitable = false;
    let (mut parent_sum, mut chunk_sum) = (0, 0);
    for (i, (u, unit)) in units.iter().zip(&input.units).enumerate() {
        ensure!(s(u, "unit_id")? == unit.unit_id, "unidades fuera de orden");
        ensure!(
            position.insert(unit.unit_id.as_str(), i).is_none(),
            "unit_id repetido"
        );
        parent_sum += n(u, "parent_count")?;
        chunk_sum += n(u, "chunk_count")?;
        for notice in u["notices"].as_array().context("faltan los avisos")? {
            uncitable |= s(notice, "code")? == "uncitable_text";
        }
    }
    ensure!(
        parent_sum == parents.len() && chunk_sum == chunks.len(),
        "los recuentos por unidad no suman el total"
    );
    let status = s(&manifest, "segmentation_status")?;
    ensure!(
        status == if uncitable { "partial" } else { "complete" },
        "segmentation_status no corresponde a los avisos"
    );
    let spans: HashMap<&str, HashSet<&str>> = input
        .units
        .iter()
        .map(|u| {
            (
                u.unit_id.as_str(),
                u.spans.keys().map(String::as_str).collect(),
            )
        })
        .collect();

    let common = |r: &Value| -> Result<()> {
        ensure!(
            r.get("document_key") == key,
            "document_key distinto del manifiesto"
        );
        ensure!(r.get("access") == access, "access distinto del manifiesto");
        ensure!(s(r, "source_status")? == source_status, "source_status");
        Ok(())
    };

    // Padres: identidad, orden, ordinales y topes.
    let mut by_id: HashMap<&str, (&Value, usize)> = HashMap::new();
    let mut counts: HashMap<&str, (usize, usize)> = HashMap::new();
    let mut last_unit = 0;
    for p in &parents {
        let unit = s(p, "unit_id")?;
        let at = *position
            .get(unit)
            .context("padre de una unidad desconocida")?;
        ensure!(at >= last_unit, "padres fuera del orden documental");
        last_unit = at;
        let count = counts.entry(unit).or_default();
        count.0 += 1;
        ensure!(
            n(p, "ordinal")? == count.0,
            "ordinales de padres no consecutivos"
        );
        let id = s(p, "parent_id")?;
        ensure!(
            id == config::parent_id(&strategy, unit, count.0),
            "parent_id"
        );
        let text = s(p, "text")?;
        let t = tokens(text);
        ensure!(
            (1..=caps.parent_max).contains(&t),
            "padre fuera del tope de tokens"
        );
        citations(p, text, &spans[unit])?;
        common(p)?;
        by_id.insert(id, (p, 0));
    }

    // Hijos: identidad, padre, cobertura y embed_text.
    let mut last_unit = 0;
    let mut covered: HashMap<&str, Vec<(usize, usize)>> = HashMap::new();
    for c in &chunks {
        let unit = s(c, "unit_id")?;
        let at = *position
            .get(unit)
            .context("hijo de una unidad desconocida")?;
        ensure!(at >= last_unit, "hijos fuera del orden documental");
        last_unit = at;
        let count = counts.entry(unit).or_default();
        count.1 += 1;
        let ordinal = n(c, "ordinal")?;
        ensure!(ordinal == count.1, "ordinales de hijos no consecutivos");
        let text = s(c, "text")?;
        ensure!(
            s(c, "chunk_id")? == config::chunk_id(&strategy, unit, ordinal, text),
            "chunk_id"
        );
        let t = tokens(text);
        ensure!(
            (1..=caps.child_max).contains(&t),
            "hijo fuera del tope de tokens"
        );
        let parent_id = s(c, "parent_id")?;
        let Some((parent, next)) = by_id.get_mut(parent_id) else {
            bail!("parent_id de un hijo sin padre");
        };
        ensure!(
            s(parent, "unit_id")? == unit,
            "hijo y padre de unidades distintas"
        );
        let parent_text = s(parent, "text")?;
        let found = parent_text[*next..]
            .find(text)
            .context("el hijo no está en su padre a continuación del anterior")?
            + *next;
        *next = found + text.len();
        covered
            .entry(parent_id)
            .or_default()
            .push((found, found + text.len()));
        let own = citations(c, text, &spans[unit])?;
        let parent_spans: HashSet<&str> = parent["citations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x["span"]["id"].as_str())
            .collect();
        ensure!(
            own.iter().all(|(_, _, id)| parent_spans.contains(id)),
            "una cita del hijo no está entre las de su padre"
        );
        let embed = s(c, "embed_text")?;
        let context = embed
            .strip_suffix(text)
            .context("embed_text no termina en el texto del hijo")?;
        if !context.is_empty() {
            ensure!(
                context.ends_with("\n\n"),
                "contexto de embed_text sin separador"
            );
            ensure!(
                tokens(context) <= caps.context_max(),
                "contexto de embed_text por encima de su límite"
            );
        }
        common(c)?;
    }
    for (unit, (p, c)) in &counts {
        let m = &units[position[unit]];
        ensure!(
            n(m, "parent_count")? == *p && n(m, "chunk_count")? == *c,
            "recuentos de la unidad distintos de sus líneas"
        );
    }
    // Cobertura: el texto citado de cada padre está en alguno de sus hijos.
    for (id, (parent, _)) in &by_id {
        let text = s(parent, "text")?;
        let spans_of = &covered.get(id).cloned().unwrap_or_default();
        ensure!(!spans_of.is_empty(), "padre sin hijos");
        for c in parent["citations"].as_array().into_iter().flatten() {
            let (a, b) = (n(c, "start_byte")?, n(c, "end_byte")?);
            for (i, ch) in text[a..b].char_indices() {
                let at = a + i;
                if !ch.is_whitespace() {
                    ensure!(
                        spans_of.iter().any(|(x, y)| (*x..*y).contains(&at)),
                        "texto citado del padre que ningún hijo cubre"
                    );
                }
            }
        }
    }
    Ok(())
}
