//! Identificadores de la conversión y de sus unidades (plan 3, I1).
//!
//! `conversion_id` identifica una conversión por lo que determina su contenido: la
//! huella del original, el perfil y la configuración (`settings_sha256`). Es el SHA-256
//! de esos tres valores en la forma canónica de la configuración. No incluye la versión
//! ni el commit del conversor: un cambio que altera el bundle sube el perfil y, con él,
//! el identificador; uno que no lo altera conserva los identificadores.
//!
//! Cada concepto declara `unit_id`, que es `conversion_id`, una barra y su ruta en el
//! bundle. Un pasaje se identifica con `unit_id` y su `source_spans[].id`.
//!
//! `document_key` (plan 3, I2) es la clave opaca con que el sistema de origen agrupa las
//! versiones de un documento. El servicio la recibe con el original, la conserva sin
//! interpretarla y no la usa en `conversion_id`: no cambia el contenido.
use crate::output::Fields;
use crate::settings::Settings;
pub(crate) use okf_bundle::identity::{MAX_KEY_LEN, compute, unit_id, valid_access, valid_key};

/// Original de una conversión: su huella y, si se recibieron, su `document_key` y sus
/// permisos (`access`, plan 3, I7).
#[derive(Clone, Debug)]
pub(crate) struct Source {
    pub(crate) sha256: String,
    pub(crate) document_key: Option<String>,
    /// JSON recibido con el original, sin interpretar ni reescribir.
    pub(crate) access: Option<String>,
}

impl Source {
    /// Original sin `document_key`.
    pub(crate) fn new(sha256: &str) -> Self {
        Source {
            sha256: sha256.to_owned(),
            document_key: None,
            access: None,
        }
    }
}

/// Identificador de una conversión con el perfil actual.
pub(crate) fn conversion_id(source_sha256: &str, settings: &Settings) -> String {
    compute(crate::version::PROFILE, &settings.sha256(), source_sha256)
}

/// Configuración, identificador de la conversión y, si existe, `document_key` para
/// `documento.md` y el informe.
pub(crate) fn annotate(fields: Fields, source: &Source, settings: &Settings) -> Fields {
    settings
        .annotate(fields)
        .with("conversion_id", conversion_id(&source.sha256, settings))
        .with_opt("document_key", source.document_key.as_deref())
        .with_opt("access", source.access.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use okf_bundle::identity::check_key;
    use yaml_serde::Value as YamlValue;

    #[test]
    fn the_identifier_depends_on_the_original_the_profile_and_the_settings() {
        let none = Settings::none();
        let a = conversion_id(&"a".repeat(64), &none);
        assert_eq!(a, conversion_id(&"a".repeat(64), &none));
        assert_eq!(a.len(), 64);
        assert_ne!(a, conversion_id(&"b".repeat(64), &none));
        assert_ne!(
            a,
            conversion_id(&"a".repeat(64), &Settings::pptx(b"fuente"))
        );
        assert_ne!(
            a,
            compute("1.3.0", &none.sha256(), &"a".repeat(64)),
            "otro perfil, otro identificador"
        );
        // Forma canónica: las tres claves ordenadas, en JSON compacto.
        let canonical = format!(
            r#"{{"profile_version":"{}","settings_sha256":"{}","source_sha256":"{}"}}"#,
            crate::version::PROFILE,
            none.sha256(),
            "a".repeat(64)
        );
        use sha2::{Digest, Sha256};
        assert_eq!(a, crate::bundle::hex(&Sha256::digest(canonical.as_bytes())));
        assert_eq!(
            unit_id(&a, "contenido/texto.md"),
            format!("{a}/contenido/texto.md")
        );
    }

    #[test]
    fn document_keys_are_short_visible_ascii_and_must_agree() {
        for ok in ["a", "sp:sites/finanzas/123", &"x".repeat(MAX_KEY_LEN)] {
            assert!(valid_key(ok), "{ok}");
        }
        for bad in [
            "",
            "con espacio",
            "línea",
            "tab\t",
            &"x".repeat(MAX_KEY_LEN + 1),
        ] {
            assert!(!valid_key(bad), "{bad}");
        }
        let with: YamlValue = yaml_serde::from_str("document_key: \"k-1\"").unwrap();
        let without: YamlValue = yaml_serde::from_str("type: x").unwrap();
        check_key(&with, &with).unwrap();
        check_key(&without, &without).unwrap();
        assert!(check_key(&with, &without).is_err());
        let bad: YamlValue = yaml_serde::from_str("document_key: \"a b\"").unwrap();
        assert!(check_key(&bad, &bad).is_err());
    }
}
