//! Identificadores de la conversión y de sus unidades (plan 3, I1).
//!
//! `conversion_id` es el SHA-256, en la forma canónica de la configuración, de la huella
//! del original, el perfil y `settings_sha256`. Cada concepto declara `unit_id`, que es
//! `conversion_id`, una barra y su ruta en el bundle. `document_key` (plan 3, I2) es la
//! clave opaca con que el sistema de origen agrupa las versiones de un documento.
use anyhow::{Result, bail};
use yaml_serde::Value as YamlValue;

/// Longitud máxima de `document_key`, en caracteres.
pub const MAX_KEY_LEN: usize = 256;

/// ¿Es `key` una `document_key` admitida? De 1 a 256 caracteres ASCII visibles (sin
/// espacios ni controles); el sistema de origen codifica cualquier otra clave.
pub fn valid_key(key: &str) -> bool {
    (1..=MAX_KEY_LEN).contains(&key.len()) && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// ¿Es `access` un JSON válido? El servicio no interpreta su contenido.
pub fn valid_access(access: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(access).is_ok()
}

pub fn compute(profile: &str, settings_sha256: &str, source_sha256: &str) -> String {
    let mut m = yaml_serde::Mapping::new();
    m.insert("profile_version".into(), profile.into());
    m.insert("settings_sha256".into(), settings_sha256.into());
    m.insert("source_sha256".into(), source_sha256.into());
    crate::settings::digest(&YamlValue::Mapping(m)).expect("valores de texto")
}

/// Identificador de la unidad que ocupa `path` en el bundle.
pub fn unit_id(conversion_id: &str, path: &str) -> String {
    format!("{conversion_id}/{path}")
}

/// `documento.md` y el informe declaran la misma `document_key`, o ninguno la declara,
/// y es una clave admitida.
pub fn check_key(document: &YamlValue, report: &YamlValue) -> Result<()> {
    for k in ["document_key", "access"] {
        if document.get(k) != report.get(k) {
            bail!("{k} difiere entre documento.md y el informe")
        }
    }
    if let Some(access) = document.get("access")
        && !access.as_str().is_some_and(valid_access)
    {
        bail!("access no es un JSON válido")
    }
    match document.get("document_key") {
        None => Ok(()),
        Some(k) if k.as_str().is_some_and(valid_key) => Ok(()),
        Some(_) => bail!("document_key no es una clave admitida"),
    }
}

/// `documento.md` y el informe declaran el mismo `conversion_id`, que corresponde a su
/// perfil, su configuración y la huella `source_sha256` del original incluido.
pub fn check(document: &YamlValue, report: &YamlValue, source_sha256: &str) -> Result<String> {
    let text = |v: &YamlValue, k: &str| v.get(k).and_then(YamlValue::as_str).map(str::to_owned);
    let declared = text(document, "conversion_id");
    if declared.is_none() || declared != text(report, "conversion_id") {
        bail!("conversion_id ausente o distinto entre documento.md y el informe")
    }
    let (Some(profile), Some(settings)) = (
        text(document, "profile_version"),
        text(document, "settings_sha256"),
    ) else {
        bail!("faltan los datos de los que sale conversion_id")
    };
    let expected = compute(&profile, &settings, source_sha256);
    if declared.as_deref() != Some(expected.as_str()) {
        bail!("conversion_id no corresponde al original, el perfil y la configuración")
    }
    Ok(expected)
}

/// El concepto `name` declara el `unit_id` que le corresponde.
pub fn check_unit(conversion_id: &str, name: &str, fm: &YamlValue) -> Result<()> {
    if fm.get("unit_id").and_then(YamlValue::as_str) != Some(unit_id(conversion_id, name).as_str())
    {
        bail!("{name}: unit_id ausente o distinto de conversion_id/{name}")
    }
    Ok(())
}
