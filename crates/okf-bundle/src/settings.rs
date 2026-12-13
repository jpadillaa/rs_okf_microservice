//! Configuración declarada de una conversión (plan 3, I3): huella canónica de
//! `conversion_settings` y comprobación de sus claves por formato.
//!
//! La huella es el SHA-256 de `conversion_settings` en forma canónica: JSON compacto, con
//! las claves de cada mapa ordenadas por sus bytes UTF-8, enteros en decimal y cadenas con
//! el escape de JSON.
use crate::format::Format;
use crate::markdown::hex;
use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use yaml_serde::Value as YamlValue;

/// Valor de un archivo de configuración que no se encuentra.
pub const MISSING: &str = "ausente";

/// SHA-256 de un valor en forma canónica.
pub fn digest(v: &YamlValue) -> Result<String> {
    let mut out = String::new();
    canonical(v, &mut out)?;
    Ok(hex(&Sha256::digest(out.as_bytes())))
}

pub fn canonical(v: &YamlValue, out: &mut String) -> Result<()> {
    match v {
        YamlValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        YamlValue::Number(n) => match n.as_i64() {
            Some(i) => out.push_str(&i.to_string()),
            None => bail!("la configuración solo admite números enteros"),
        },
        YamlValue::String(s) => out.push_str(&serde_json::to_string(s)?),
        YamlValue::Sequence(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(item, out)?;
            }
            out.push(']');
        }
        YamlValue::Mapping(m) => {
            let mut entries = Vec::with_capacity(m.len());
            for (k, v) in m {
                let Some(k) = k.as_str() else {
                    bail!("la configuración solo admite claves de texto")
                };
                entries.push((k, v));
            }
            entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            out.push('{');
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k)?);
                out.push(':');
                canonical(v, out)?;
            }
            out.push('}');
        }
        _ => bail!("la configuración solo admite mapas, listas, textos, enteros y booleanos"),
    }
    Ok(())
}

/// Claves de `conversion_settings` según el formato, en orden; las de `ocr` se comprueban
/// aparte porque dependen de que esté activo.
fn expected_keys(format: Format) -> &'static [&'static str] {
    match format {
        Format::Docx | Format::Xlsx => &[],
        Format::Pptx => &["view_font_sha256"],
        Format::Pdf => &["max_image_pixels", "ocr"],
    }
}

fn keys(v: &YamlValue) -> Option<Vec<&str>> {
    let mut k: Vec<&str> = v
        .as_mapping()?
        .keys()
        .map(|k| k.as_str())
        .collect::<Option<_>>()?;
    k.sort_unstable();
    Some(k)
}

fn is_sha256(v: Option<&YamlValue>) -> bool {
    v.and_then(YamlValue::as_str)
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// El documento y el informe declaran la misma configuración, con las claves de su
/// formato, y su huella coincide con la recalculada.
pub fn check(format: Format, document: &YamlValue, report: &YamlValue) -> Result<()> {
    for k in ["conversion_settings", "settings_sha256", "reproducible"] {
        if document.get(k) != report.get(k) {
            bail!("{k} difiere entre documento.md y el informe")
        }
    }
    let Some(settings) = document.get("conversion_settings") else {
        bail!("documento.md no declara conversion_settings")
    };
    if keys(settings).as_deref() != Some(expected_keys(format)) {
        bail!("conversion_settings no tiene las claves del formato {format:?}")
    }
    match format {
        Format::Pptx if !is_sha256(settings.get("view_font_sha256")) => {
            bail!("conversion_settings.view_font_sha256 no es una huella SHA-256")
        }
        Format::Pdf => check_pdf(settings, crate::profile::declares_image_ocr(document))?,
        _ => {}
    }
    if document.get("settings_sha256").and_then(YamlValue::as_str)
        != Some(digest(settings)?.as_str())
    {
        bail!("settings_sha256 no corresponde a conversion_settings")
    }
    if document
        .get("reproducible")
        .is_some_and(|r| r.as_bool() != Some(false))
    {
        bail!("reproducible solo se declara, con false, cuando la conversión no lo es")
    }
    Ok(())
}

/// `images`: la configuración declara el límite de imágenes con OCR (perfil 1.18.0).
fn check_pdf(settings: &YamlValue, images: bool) -> Result<()> {
    if settings
        .get("max_image_pixels")
        .and_then(YamlValue::as_u64)
        .is_none()
    {
        bail!("conversion_settings.max_image_pixels no es un entero positivo")
    }
    let ocr = &settings["ocr"];
    let enabled = ocr.get("enabled").and_then(YamlValue::as_bool);
    // El límite de imágenes con OCR existe desde el perfil 1.18.0 (plan 4, Q1).
    let expected: &[&str] = match (enabled, images) {
        (Some(false), _) => &["enabled"],
        (Some(true), true) => &[
            "det_sha256",
            "dict_sha256",
            "enabled",
            "max_images",
            "max_pages",
            "rec_sha256",
            "timeout_s",
        ],
        (Some(true), false) => &[
            "det_sha256",
            "dict_sha256",
            "enabled",
            "max_pages",
            "rec_sha256",
            "timeout_s",
        ],
        (None, _) => bail!("conversion_settings.ocr.enabled no es un booleano"),
    };
    if keys(ocr).as_deref() != Some(expected) {
        bail!("conversion_settings.ocr no tiene las claves esperadas")
    }
    if enabled == Some(true) {
        for k in ["max_pages", "max_images", "timeout_s"] {
            if (k != "max_images" || images) && ocr.get(k).and_then(YamlValue::as_u64).is_none() {
                bail!("conversion_settings.ocr.{k} no es un entero")
            }
        }
        for k in ["det_sha256", "rec_sha256", "dict_sha256"] {
            let v = ocr.get(k);
            if !is_sha256(v) && v.and_then(YamlValue::as_str) != Some(MISSING) {
                bail!("conversion_settings.ocr.{k} no es una huella SHA-256 ni «{MISSING}»")
            }
        }
    }
    Ok(())
}
