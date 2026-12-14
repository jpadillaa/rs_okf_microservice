//! Configuración que cambia el contenido del bundle (plan 3, I3). `documento.md` y el
//! informe la declaran en `conversion_settings`, con su huella `settings_sha256`, para que
//! dos conversiones del mismo original puedan compararse: si la huella coincide, la
//! configuración es la misma. Solo cuentan los parámetros que cambian el bundle de ese
//! formato; los límites que rechazan el trabajo no.
//!
//! La huella es el SHA-256 de `conversion_settings` en forma canónica: JSON compacto, con
//! las claves de cada mapa ordenadas por sus bytes UTF-8, enteros en decimal y cadenas con
//! el escape de JSON. Se calcula sobre el frontmatter ya escrito y leído, igual que la
//! recalcula el validador.
use crate::bundle::hex;
use crate::output::Fields;
use crate::worker::Config;
use okf_bundle::settings::{MISSING, digest};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Configuración declarada de una conversión.
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    values: Fields,
    /// Falso si el resultado depende del tiempo de ejecución (el OCR dejó páginas sin
    /// transcribir por agotar su plazo).
    reproducible: bool,
}

impl Settings {
    /// DOCX y XLSX: ningún parámetro cambia su bundle.
    pub(crate) fn none() -> Self {
        Settings {
            values: Fields::new(),
            reproducible: true,
        }
    }
    /// PPTX: la fuente con que se dibujan las vistas.
    pub(crate) fn pptx(font: &[u8]) -> Self {
        Settings {
            values: Fields::new().with("view_font_sha256", hex(&Sha256::digest(font))),
            reproducible: true,
        }
    }
    /// PDF: el límite de píxeles de las imágenes y, con el OCR activo, sus límites de
    /// páginas y de imágenes, el plazo del que sale su presupuesto de tiempo y la huella
    /// de los modelos.
    pub(crate) fn pdf(cfg: &Config) -> Self {
        let mut ocr = Fields::new().with("enabled", cfg.ocr.enabled);
        if cfg.ocr.enabled {
            ocr = ocr
                .with("max_pages", cfg.ocr.max_pages)
                .with("max_images", cfg.ocr.max_images)
                .with("timeout_s", cfg.timeout.as_secs());
            let files = cfg.ocr.model.files();
            for (key, file) in ["det_sha256", "rec_sha256", "dict_sha256"]
                .into_iter()
                .zip(files)
            {
                ocr = ocr.with(key, file_sha256(&cfg.ocr.models_dir.join(file)));
            }
        }
        Settings {
            values: Fields::new()
                .with("max_image_pixels", cfg.max_image_pixels)
                .with("ocr", ocr),
            reproducible: true,
        }
    }
    /// Marca la conversión como no reproducible.
    pub(crate) fn time_dependent(mut self, on: bool) -> Self {
        self.reproducible &= !on;
        self
    }
    /// Añade `conversion_settings`, `settings_sha256` y, si procede, `reproducible: false`.
    pub(crate) fn annotate(&self, fields: Fields) -> Fields {
        let fields = fields
            .with("conversion_settings", self.values.clone())
            .with("settings_sha256", self.sha256());
        if self.reproducible {
            fields
        } else {
            fields.with("reproducible", false)
        }
    }
    /// Huella canónica de los valores, calculada sobre su forma YAML leída.
    pub(crate) fn sha256(&self) -> String {
        let md = Fields::new()
            .with("conversion_settings", self.values.clone())
            .frontmatter();
        let fm = crate::bundle::frontmatter(&md).expect("frontmatter propio legible");
        digest(&fm["conversion_settings"]).expect("configuración representable")
    }
}

fn file_sha256(path: &Path) -> String {
    std::fs::read(path).map_or_else(|_| MISSING.into(), |b| hex(&Sha256::digest(&b)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::Format;
    use okf_bundle::settings::{canonical, check};
    use yaml_serde::Value as YamlValue;

    /// Frontmatter con la configuración, como el de un bundle del perfil actual.
    fn parsed(s: &Settings) -> YamlValue {
        let fields = Fields::new().with("profile_version", crate::version::PROFILE);
        crate::bundle::frontmatter(&s.annotate(fields).frontmatter()).unwrap()
    }

    #[test]
    fn canonical_form_sorts_keys_and_is_compact() {
        let v: YamlValue = yaml_serde::from_str("b: 1\na: {d: \"x\\\"y\", c: true}").unwrap();
        let mut out = String::new();
        canonical(&v, &mut out).unwrap();
        assert_eq!(out, r#"{"a":{"c":true,"d":"x\"y"},"b":1}"#);
        // Huella de un mapa vacío, la de DOCX y XLSX: SHA-256 de `{}`.
        assert_eq!(
            Settings::none().sha256(),
            "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        );
        let float: YamlValue = yaml_serde::from_str("a: 1.5").unwrap();
        assert!(digest(&float).is_err());
    }

    #[test]
    fn the_hash_changes_with_any_setting_and_only_then() {
        let cfg = Config::default();
        let base = Settings::pdf(&cfg).sha256();
        assert_eq!(base, Settings::pdf(&cfg).sha256());
        let mut ocr = cfg.clone();
        ocr.ocr.enabled = true;
        ocr.ocr.models_dir = "/nonexistent/okf-ocr".into();
        let with_ocr = Settings::pdf(&ocr).sha256();
        assert_ne!(base, with_ocr);
        let mut pages = ocr.clone();
        pages.ocr.max_pages += 1;
        assert_ne!(with_ocr, Settings::pdf(&pages).sha256());
        let mut images = ocr.clone();
        images.ocr.max_images += 1;
        assert_ne!(with_ocr, Settings::pdf(&images).sha256());
        let mut pixels = cfg.clone();
        pixels.max_image_pixels -= 1;
        assert_ne!(base, Settings::pdf(&pixels).sha256());
        // Lo que no cambia el bundle PDF no entra en la huella.
        let mut other = cfg.clone();
        other.max_slides += 1;
        other.timeout *= 2;
        assert_eq!(base, Settings::pdf(&other).sha256());
        assert_ne!(Settings::pptx(b"a").sha256(), Settings::pptx(b"b").sha256());
    }

    #[test]
    fn the_validator_recomputes_and_checks_the_keys_of_each_format() {
        let pdf = parsed(&Settings::pdf(&Config::default()));
        check(Format::Pdf, &pdf, &pdf).unwrap();
        assert!(check(Format::Docx, &pdf, &pdf).is_err());
        let mut altered = pdf.clone();
        altered["conversion_settings"]["max_image_pixels"] = 1.into();
        assert!(check(Format::Pdf, &altered, &altered).is_err());
        assert!(check(Format::Pdf, &pdf, &altered).is_err());
        let mut ocr = Config::default();
        ocr.ocr.enabled = true;
        ocr.ocr.models_dir = "/nonexistent/okf-ocr".into();
        let late = parsed(&Settings::pdf(&ocr).time_dependent(true));
        assert_eq!(late["reproducible"], YamlValue::Bool(false));
        check(Format::Pdf, &late, &late).unwrap();
        let mut claimed = late.clone();
        claimed["reproducible"] = true.into();
        assert!(check(Format::Pdf, &claimed, &claimed).is_err());
        // Antes del perfil 1.18.0, la configuración del OCR no declara el límite de
        // imágenes; desde él, lo exige.
        let mut previous = late.clone();
        previous["profile_version"] = "1.17.0".into();
        assert!(check(Format::Pdf, &previous, &previous).is_err());
        let ocr_settings = previous["conversion_settings"]["ocr"]
            .as_mapping_mut()
            .unwrap();
        ocr_settings.remove("max_images");
        let digest_now = digest(&previous["conversion_settings"]).unwrap();
        previous["settings_sha256"] = digest_now.into();
        check(Format::Pdf, &previous, &previous).unwrap();
        let mut current = previous.clone();
        current["profile_version"] = crate::version::PROFILE.into();
        assert!(check(Format::Pdf, &current, &current).is_err());
        let pptx = parsed(&Settings::pptx(b"fuente"));
        check(Format::Pptx, &pptx, &pptx).unwrap();
        let none = parsed(&Settings::none());
        check(Format::Xlsx, &none, &none).unwrap();
        let mut missing = none.clone();
        missing
            .as_mapping_mut()
            .unwrap()
            .remove("conversion_settings");
        assert!(check(Format::Xlsx, &missing, &missing).is_err());
    }
}
