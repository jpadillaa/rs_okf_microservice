//! Validación de un bundle ZIP sin extraer sus entradas: primero el contenedor (rutas,
//! límites, tamaños y CRC) y después las reglas del perfil y la integridad frente al
//! original incluido.
use crate::error::{Cause, rejection};
use crate::markdown::{
    GENERATED, REF_OPEN, REF_TEXT, SPAN_MARKER, UNRESOLVED, block_spans_path, concept_spans,
    frontmatter, hex, link_targets, local_target, read_text,
};
use crate::{Format, reject};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Component, Path},
};
use yaml_serde::Value as YamlValue;
use zip::ZipArchive;

/// Límites del contenedor.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Número máximo de entradas.
    pub entries: usize,
    /// Tamaño descomprimido máximo de una entrada, en bytes.
    pub entry_bytes: u64,
    /// Tamaño descomprimido máximo del bundle, en bytes.
    pub total_bytes: u64,
}

/// Comprobaciones propias de cada formato, que releen el original incluido. Las aporta
/// el productor, que tiene los lectores; se ejecutan después de las comunes.
pub trait FormatChecks {
    fn check(
        &self,
        format: Format,
        z: &mut ZipArchive<fs::File>,
        names: &HashSet<String>,
        original: &[u8],
    ) -> Result<()>;
}

/// Solo las comprobaciones comunes, para un consumidor sin lectores de los formatos.
pub struct NoFormatChecks;

impl FormatChecks for NoFormatChecks {
    fn check(
        &self,
        _: Format,
        _: &mut ZipArchive<fs::File>,
        _: &HashSet<String>,
        _: &[u8],
    ) -> Result<()> {
        Ok(())
    }
}

pub fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\\')
        && !name.contains(':')
        && Path::new(name)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        && !name.split('/').any(|s| s == "." || s == "..")
}

fn open(path: &Path) -> Result<ZipArchive<fs::File>> {
    let file = fs::File::open(path).map_err(|e| rejection(Cause::UnreadableZip, e.to_string()))?;
    ZipArchive::new(file).map_err(|e| rejection(Cause::UnreadableZip, e.to_string()))
}

/// Valida el contenedor ZIP de `path` y, si lo supera, el bundle que contiene.
pub fn container(path: &Path, limits: Limits, checks: &dyn FormatChecks) -> Result<()> {
    entries(path, limits)?;
    bundle(path, checks)
}

/// Solo el contenedor: ZIP legible, rutas internas y únicas, límites de entradas y de
/// tamaño, y tamaño real y CRC de cada entrada. No lee el contenido del perfil.
pub fn entries(path: &Path, limits: Limits) -> Result<()> {
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        reject!(
            Cause::UnsafeEntry,
            "el bundle no puede ser un enlace simbólico"
        )
    }
    let mut zip = open(path)?;
    if zip.len() > limits.entries {
        reject!(Cause::LimitExceeded, "demasiadas entradas en el bundle")
    }
    let unreadable = |e: zip::result::ZipError| rejection(Cause::UnreadableZip, e.to_string());
    let mut names = HashSet::new();
    let mut total = 0u64;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).map_err(unreadable)?;
        let name = entry.name().map_err(unreadable)?;
        if !safe_name(&name) || entry.is_symlink() || !names.insert(name.clone().into_owned()) {
            reject!(
                Cause::UnsafeEntry,
                "ruta insegura o repetida en el bundle: {name}"
            )
        }
        let declared = entry.size();
        if declared > limits.entry_bytes {
            reject!(Cause::LimitExceeded, "entrada del bundle demasiado grande")
        }
        total = total
            .checked_add(declared)
            .context("tamaño del bundle desbordado")?;
        if total > limits.total_bytes {
            reject!(Cause::LimitExceeded, "bundle expandido demasiado grande")
        }
        // Comprueba también el contenido real y su CRC antes de los lectores del perfil.
        let read = std::io::copy(
            &mut entry.take(limits.entry_bytes + 1),
            &mut std::io::sink(),
        )
        .map_err(|e| rejection(Cause::UnreadableZip, e.to_string()))?;
        if read != declared {
            reject!(
                Cause::UnreadableZip,
                "tamaño real distinto del declarado en el bundle"
            )
        }
    }
    Ok(())
}

/// Reglas del perfil sobre un ZIP cuyo contenedor ya se comprobó.
pub fn bundle(path: &Path, checks: &dyn FormatChecks) -> Result<()> {
    let mut z = open(path)?;
    let names: std::collections::HashSet<String> = (0..z.len())
        .map(|i| Ok(z.by_index(i)?.name()?.into_owned()))
        .collect::<zip::result::ZipResult<_>>()?;
    // El original conservado determina el formato y sus comprobaciones propias.
    let originals: Vec<&String> = names
        .iter()
        .filter(|n| n.starts_with("references/original."))
        .collect();
    let format = match originals.as_slice() {
        [o] => o
            .rsplit_once('.')
            .and_then(|(_, ext)| Format::from_extension(ext))
            .ok_or_else(|| {
                rejection(
                    Cause::UnsupportedFormat,
                    format!("formato de original no admitido: {o}"),
                )
            })?,
        _ => reject!(
            Cause::UnsupportedFormat,
            "el bundle debe contener exactamente un references/original.<extensión>"
        ),
    };
    for req in [
        "index.md",
        "contenido/index.md",
        "documento.md",
        "conversion-report.md",
    ] {
        if !names.contains(req) {
            bail!("bundle no contiene {req}")
        }
    }
    let document = frontmatter(&read_text(&mut z, "documento.md")?)?;
    let report = frontmatter(&read_text(&mut z, "conversion-report.md")?)?;
    crate::profile::check(&document, &report)?;
    if crate::profile::declares_settings(&document) {
        crate::settings::check(format, &document, &report)?;
    }
    let conversion_id = if crate::profile::declares_ids(&document) {
        // Se recalcula con la huella real del original; la declarada se comprueba
        // después, frente al original, con su propio mensaje.
        let mut hasher = Sha256::new();
        std::io::copy(&mut z.by_name(&format.original_entry())?, &mut hasher)?;
        let source = hex(&hasher.finalize());
        Some(crate::identity::check(&document, &report, &source)?)
    } else {
        None
    };
    crate::identity::check_key(&document, &report)?;
    let relations = crate::profile::declares_relations(&document);
    let mut nodes = Vec::new();
    // Conceptos con referencias internas marcadas como sin destino (plan 3, I5).
    let mut marked = Vec::new();
    let mut root = String::new();
    z.by_name("index.md")?.read_to_string(&mut root)?;
    let rootfm = frontmatter(&root)?;
    if rootfm.get("okf_version").and_then(YamlValue::as_str) != Some("0.2") {
        reject!(
            Cause::UnsupportedProfile,
            "index.md no declara okf_version 0.2"
        )
    }
    let mut linked = std::collections::HashSet::new();
    // Archivos de localizadores de bloque declarados por su concepto (perfil 1.17.0).
    let mut block_files = std::collections::HashSet::new();
    for name in names.iter().filter(|n| n.ends_with(".md")) {
        let mut md = String::new();
        z.by_name(name)?.read_to_string(&mut md)?;
        let mut span_ids: Vec<String> = Vec::new();
        let reserved = name == "index.md" || name == "contenido/index.md" || name == "log.md";
        if md.contains(REF_OPEN) && md.contains(REF_TEXT) {
            bail!("{name}: enlace interno sin resolver")
        }
        if md.contains(UNRESOLVED) {
            marked.push(name.clone());
        }
        if !reserved {
            let fm = frontmatter(&md)?;
            if let Some(id) = &conversion_id {
                crate::identity::check_unit(id, name, &fm)?;
            }
            if relations {
                nodes.push(crate::relations::node(name, &fm)?);
            }
            if fm
                .get("type")
                .and_then(YamlValue::as_str)
                .filter(|x| !x.trim().is_empty())
                .is_none()
            {
                bail!("concepto {name} carece de type")
            }
            if name != "conversion-report.md"
                && (fm.get("title").is_none()
                    || fm.get("description").is_none()
                    || fm.get("sources").is_none()
                    || fm.get("generated").is_none())
            {
                bail!("concepto {name} carece de metadatos requeridos")
            }
            let sources = fm
                .get("sources")
                .and_then(YamlValue::as_sequence)
                .map(Vec::as_slice)
                .unwrap_or_default();
            for source in sources {
                if let Some(resource) = source.get("resource").and_then(YamlValue::as_str) {
                    let resource = resource.trim_start_matches('/');
                    if !names.contains(resource) {
                        bail!("recurso de origen sin resolver en {name}: {resource}")
                    }
                }
            }
            // Cada localizador apunta a una fuente declarada en el mismo concepto.
            let source_ids: Vec<&str> = sources
                .iter()
                .filter_map(|s| s.get("id").and_then(YamlValue::as_str))
                .collect();
            let spans = concept_spans(&mut z, &names, name, &fm)?;
            if fm.get("block_spans").is_some() {
                block_files.insert(block_spans_path(name));
            }
            span_ids = spans
                .iter()
                .filter_map(|s| s.get("id").and_then(YamlValue::as_str).map(str::to_string))
                .collect();
            let unique: std::collections::HashSet<&String> = span_ids.iter().collect();
            if unique.len() != span_ids.len() {
                reject!(
                    Cause::InvalidLocator,
                    "{name} repite el identificador de un localizador"
                )
            }
            for span in &spans {
                let source = span.get("source_id").and_then(YamlValue::as_str);
                if !source.is_some_and(|s| source_ids.contains(&s)) {
                    reject!(
                        Cause::InvalidLocator,
                        "source_spans de {name} cita una fuente no declarada: {source:?}"
                    )
                }
            }
        } else if name != "index.md" && md.starts_with("---\n") {
            bail!("{name} es un índice reservado y no admite frontmatter; solo el índice raíz")
        }
        for target in link_targets(&md) {
            if let Some(t) = local_target(name, target) {
                if !names.contains(&t) {
                    bail!("enlace interno sin resolver en {name}: {target}")
                }
                linked.insert(t);
            }
        }
        // Cada marcador de pasaje resuelve a un localizador del mismo concepto.
        for (i, _) in md.match_indices(SPAN_MARKER) {
            let rest = &md[i + SPAN_MARKER.len()..];
            let id = rest.split(" -->").next().unwrap_or_default().trim();
            if !span_ids.iter().any(|s| s == id) {
                reject!(
                    Cause::InvalidLocator,
                    "marcador de pasaje sin localizador en {name}: {id}"
                )
            }
            // El marcador corresponde al bloque siguiente, que debe existir.
            let next = rest
                .split_once(" -->\n")
                .map(|(_, after)| after.lines().next().unwrap_or_default())
                .unwrap_or_default();
            if next.trim().is_empty() || next.starts_with(SPAN_MARKER) {
                reject!(
                    Cause::InvalidLocator,
                    "marcador de pasaje sin bloque a continuación en {name}: {id}"
                )
            }
        }
        // El marcador de texto generado (plan 3, I8) también precede a un bloque.
        for (i, _) in md.match_indices(GENERATED) {
            let next = md[i..].lines().nth(1).unwrap_or_default().trim();
            if next.is_empty() || next.starts_with("<!--") {
                bail!("marcador de texto generado sin bloque a continuación en {name}")
            }
        }
    }
    // Toda imagen o archivo de datos adjunto se enlaza desde algún concepto.
    if let Some(orphan) = names
        .iter()
        .find(|n| n.starts_with("assets/") && !n.ends_with('/') && !linked.contains(*n))
    {
        bail!("el recurso {orphan} no está enlazado desde ningún concepto")
    }
    if let Some(orphan) = names
        .iter()
        .find(|n| n.ends_with(".spans.json") && !block_files.contains(*n))
    {
        reject!(
            Cause::InvalidLocator,
            "el archivo de localizadores {orphan} no pertenece a ningún concepto"
        )
    }
    // Toda referencia marcada como sin destino se declara en el informe.
    if !marked.is_empty() && !read_text(&mut z, "conversion-report.md")?.contains("sin destino") {
        bail!(
            "referencias internas sin destino no declaradas en el informe: {}",
            marked.join(", ")
        )
    }
    against_original(&mut z, &names, format, checks)?;
    // Después de las comprobaciones de cada formato, que explican mejor un índice
    // desordenado.
    if relations {
        crate::relations::check(&nodes, &read_text(&mut z, "contenido/index.md")?)?;
    }
    Ok(())
}

/// Integridad frente al original: la huella SHA-256 del informe y de `documento.md`,
/// y después las comprobaciones propias del formato.
pub fn against_original(
    z: &mut ZipArchive<fs::File>,
    names: &std::collections::HashSet<String>,
    format: Format,
    checks: &dyn FormatChecks,
) -> Result<()> {
    let entry = format.original_entry();
    let mut file = z.by_name(&entry)?;
    // Sin reserva, leer un original grande duplica la capacidad por pasos y llega a
    // tener dos copias a la vez. El tamaño de una entrada sin comprimir está acotado
    // por el propio ZIP; el de una comprimida no se cree antes de descomprimirla.
    let mut original = if file.compression() == zip::CompressionMethod::Stored {
        Vec::with_capacity(usize::try_from(file.size()).unwrap_or(0))
    } else {
        Vec::new()
    };
    file.read_to_end(&mut original)?;
    drop(file);
    let hash = hex(&Sha256::digest(&original));
    let report = read_text(z, "conversion-report.md")?;
    if frontmatter(&report)?
        .get("sha256")
        .and_then(YamlValue::as_str)
        != Some(hash.as_str())
    {
        reject!(
            Cause::HashMismatch,
            "el SHA-256 del informe no coincide con {entry}"
        )
    }
    let doc_hash = frontmatter(&read_text(z, "documento.md")?)?
        .get("source_file")
        .and_then(|f| f.get("sha256"))
        .and_then(YamlValue::as_str)
        .map(str::to_string);
    if doc_hash.as_deref() != Some(hash.as_str()) {
        reject!(
            Cause::HashMismatch,
            "el SHA-256 de documento.md no coincide con {entry}"
        )
    }
    checks.check(format, z, names, &original)
}
