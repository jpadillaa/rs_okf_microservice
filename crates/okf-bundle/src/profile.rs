//! Versión del perfil documental del bundle y perfiles anteriores admitidos (plan 2, C9).
use crate::error::Cause;
use crate::reject;
use yaml_serde::Value as YamlValue;

pub const PROFILE: &str = "1.28.0";

/// Perfiles anteriores cuyos bundles siguen siendo válidos: 1.1.0 añadió reglas para
/// páginas que un bundle 1.0.0 no puede contener (OCR del servicio), 1.2.0 solo cambia
/// qué guiones de fin de línea conserva el texto PDF, que el validador no comprueba,
/// 1.3.0 añade la configuración de la conversión, 1.4.0 sus identificadores, 1.5.0 la
/// `document_key` opcional, 1.6.0 las relaciones entre conceptos, 1.7.0 las referencias
/// internas resueltas o marcadas y el inventario de externas, 1.8.0 las cajas PDF y
/// los localizadores de forma PPTX, 1.9.0 el marcador del texto generado y 1.10.0 los
/// permisos recibidos (`access`), que los anteriores no declaran. 1.11.0 reconstruye
/// títulos PDF fragmentados. 1.12.0 reconstruye tablas por columnas estables y listados
/// con notas laterales, sin cambiar la validación de los bundles anteriores. 1.13.0 separa cabeceras
/// variables y reúne numeración lateral con su título confirmado. 1.14.0 conserva
/// vistas y navegación de exportaciones por diapositivas. 1.15.0 reconoce el OCR previo
/// invisible y 1.16.0 recupera listados de esa capa. 1.17.0 lleva los localizadores de
/// bloque PDF a su archivo `.spans.json`; los anteriores los tienen en el frontmatter.
/// 1.18.0 transcribe con OCR el texto de las imágenes de contenido y declara su límite.
/// 1.19.0 lee como columnas, y no como tabla, dos columnas de texto corrido (un índice),
/// sin cambiar la validación de los bundles anteriores. 1.20.0 lee por columnas, y no
/// como tabla, los rótulos de una figura con pie numerado. 1.21.0 no escribe como tabla
/// una sola fila lógica de celdas cuyas líneas se continúan. 1.22.0 no escribe un espacio
/// entre dos letras que se tocan (ligaduras expandidas, interletraje). 1.23.0 escribe
/// como una tabla el contenido formado por filas de número, título y página. 1.24.0 lleva
/// los localizadores de forma PPTX, de bloque DOCX y de región en línea y muestra XLSX a su
/// archivo `.spans.json`; los anteriores los tienen en el frontmatter. 1.25.0 infiere
/// encabezados PDF numerados y repara líneas, acentos y énfasis, sin cambiar la
/// validación de los bundles anteriores. 1.26.0 acota al rango con contenido las celdas
/// combinadas XLSX que salen de él, sin cambiar la validación de los bundles anteriores.
/// 1.27.0 escribe las ligaduras PDF como sus letras e infiere títulos PDF solo en negrita,
/// sin cambiar la validación de los bundles anteriores. 1.28.0 amplía la inferencia de
/// esos títulos, también sin cambiarla.
pub const PREVIOUS_PROFILES: [&str; 28] = [
    "1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0", "1.7.0", "1.8.0", "1.9.0",
    "1.10.0", "1.11.0", "1.12.0", "1.13.0", "1.14.0", "1.15.0", "1.16.0", "1.17.0", "1.18.0",
    "1.19.0", "1.20.0", "1.21.0", "1.22.0", "1.23.0", "1.24.0", "1.25.0", "1.26.0", "1.27.0",
];

/// Perfiles anteriores al OCR de imágenes y a su límite (plan 4, Q1).
const WITHOUT_IMAGE_OCR: [&str; 18] = [
    "1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0", "1.7.0", "1.8.0", "1.9.0",
    "1.10.0", "1.11.0", "1.12.0", "1.13.0", "1.14.0", "1.15.0", "1.16.0", "1.17.0",
];

/// Perfiles anteriores a `conversion_settings` (plan 3, I3).
const WITHOUT_SETTINGS: [&str; 3] = ["1.0.0", "1.1.0", "1.2.0"];

/// Perfiles anteriores a `conversion_id` y `unit_id` (plan 3, I1).
const WITHOUT_IDS: [&str; 4] = ["1.0.0", "1.1.0", "1.2.0", "1.3.0"];

/// Perfiles anteriores a `parent`, `previous` y `next` (plan 3, I4).
const WITHOUT_RELATIONS: [&str; 6] = ["1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0"];

/// ¿Debe el bundle declarar `conversion_settings`? Desde el perfil 1.3.0; un bundle
/// heredado sin versión tampoco la tiene.
pub fn declares_settings(document: &yaml_serde::Value) -> bool {
    document
        .get("profile_version")
        .and_then(yaml_serde::Value::as_str)
        .is_some_and(|v| !WITHOUT_SETTINGS.contains(&v))
}

/// ¿Debe el bundle declarar `conversion_id` y `unit_id`? Desde el perfil 1.4.0.
pub fn declares_ids(document: &yaml_serde::Value) -> bool {
    document
        .get("profile_version")
        .and_then(yaml_serde::Value::as_str)
        .is_some_and(|v| !WITHOUT_IDS.contains(&v))
}

/// ¿Declara la configuración del OCR su límite de imágenes? Desde el perfil 1.18.0.
pub fn declares_image_ocr(document: &yaml_serde::Value) -> bool {
    document
        .get("profile_version")
        .and_then(yaml_serde::Value::as_str)
        .is_some_and(|v| !WITHOUT_IMAGE_OCR.contains(&v))
}

/// ¿Debe el bundle declarar las relaciones entre conceptos? Desde el perfil 1.6.0.
pub fn declares_relations(document: &yaml_serde::Value) -> bool {
    document
        .get("profile_version")
        .and_then(yaml_serde::Value::as_str)
        .is_some_and(|v| !WITHOUT_RELATIONS.contains(&v))
}

/// Reconoce el perfil previo al versionado; para bundles versionados, ambos registros
/// deben coincidir y este binario debe conocer el contrato declarado.
pub fn check(document: &yaml_serde::Value, report: &yaml_serde::Value) -> anyhow::Result<()> {
    let keys = ["converter_version", "converter_commit", "profile_version"];
    if keys
        .iter()
        .all(|k| document.get(k).is_none() && report.get(k).is_none())
    {
        return Ok(());
    }
    let field =
        |v: &YamlValue| keys.map(|k| v.get(k).and_then(YamlValue::as_str).map(str::to_owned));
    // Versión y commit del conversor y versión del perfil, en el orden de `keys`.
    let doc = field(document);
    let rep = field(report);
    if doc != rep
        || keys.iter().any(|k| {
            document
                .get(k)
                .and_then(yaml_serde::Value::as_str)
                .is_none_or(str::is_empty)
        })
    {
        anyhow::bail!(
            "versiones del conversor o del perfil ausentes o incoherentes entre documento e informe"
        )
    }
    let known = |v: &str| v == PROFILE || PREVIOUS_PROFILES.contains(&v);
    if !doc[2].as_deref().is_some_and(known) {
        reject!(
            Cause::UnsupportedProfile,
            "versión del perfil no admitida: {:?}",
            doc[2]
        )
    }
    let commit = doc[1].as_deref().unwrap();
    if commit != "unknown" && !(commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        anyhow::bail!("commit del conversor inválido")
    }
    Ok(())
}
