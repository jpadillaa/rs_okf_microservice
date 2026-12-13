//! Admisión del bundle de entrada (especificación del segmentador, §1; plan 5, SEG1).
//!
//! En orden: el contenedor ZIP (legible, rutas internas y únicas, límites), el perfil
//! declarado frente a los que admite este contrato, las reglas comunes del perfil con
//! `okf-bundle` y, por último, el frontmatter y los archivos `.spans.json` frente al
//! esquema empacado de la versión del bundle. Las comprobaciones que releen el original
//! con los lectores de cada formato son del productor y no se repiten aquí.
//!
//! Los diagnósticos nombran la regla y la ruta interna afectada, nunca el contenido del
//! original ni el valor de `access`.
use okf_bundle::{Cause, Format, Limits, NoFormatChecks, markdown};
use serde_json::Value;
use std::{fmt, fs, path::Path};
use yaml_serde::Value as YamlValue;
use zip::ZipArchive;

/// Perfiles documentales que admite la versión 1.0 del contrato del segmentador. Tienen
/// los mismos campos, localizadores y archivos.
pub const PROFILES: [&str; 5] = ["1.24.0", "1.25.0", "1.26.0", "1.27.0", "1.28.0"];

/// Esquema del frontmatter del perfil 1.28.0. Los de 1.24.0 a 1.27.0 solo difieren en la
/// constante de `profile_version`.
const SCHEMA: &str = include_str!("../../../docs/especificacion/perfil-1.28.0.schema.json");

/// Código de rechazo de la admisión, como lo devuelve la API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    /// Cuerpo vacío o ZIP ilegible (`400`).
    InvalidArchive,
    /// Límite de entradas o de tamaño expandido superado (`413`).
    LimitExceeded,
    /// Perfil anterior, posterior o desconocido (`422`).
    UnsupportedProfile,
    /// Original de un formato no admitido (`422`).
    UnsupportedFormat,
    /// Cualquier otra infracción del perfil (`422`).
    InvalidBundle,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Code::InvalidArchive => "invalid_archive",
            Code::LimitExceeded => "limit_exceeded",
            Code::UnsupportedProfile => "unsupported_profile",
            Code::UnsupportedFormat => "unsupported_format",
            Code::InvalidBundle => "invalid_bundle",
        }
    }
    pub fn http_status(self) -> u16 {
        match self {
            Code::InvalidArchive => 400,
            Code::LimitExceeded => 413,
            Code::UnsupportedProfile | Code::UnsupportedFormat | Code::InvalidBundle => 422,
        }
    }
}

/// Rechazo de la admisión.
#[derive(Debug)]
pub struct Refusal {
    pub code: Code,
    pub message: String,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for Refusal {}

fn refuse(code: Code, message: impl Into<String>) -> Refusal {
    Refusal {
        code,
        message: message.into(),
    }
}

/// Bundle admitido.
#[derive(Debug)]
pub struct Admitted {
    pub profile: String,
    pub format: Format,
    /// `complete` o `partial`, del informe.
    pub status: String,
}

/// Código de la admisión para una causa de `okf-bundle`.
fn code(cause: Cause) -> Code {
    match cause {
        Cause::UnreadableZip => Code::InvalidArchive,
        Cause::LimitExceeded => Code::LimitExceeded,
        Cause::UnsupportedProfile => Code::UnsupportedProfile,
        Cause::UnsupportedFormat => Code::UnsupportedFormat,
        Cause::UnsafeEntry | Cause::HashMismatch | Cause::InvalidLocator | Cause::Invalid => {
            Code::InvalidBundle
        }
    }
}

fn from_bundle(error: anyhow::Error) -> Refusal {
    refuse(code(okf_bundle::cause(&error)), format!("{error:#}"))
}

/// Admite el ZIP de `path` o explica por qué no.
pub fn admit(path: &Path, limits: Limits) -> Result<Admitted, Refusal> {
    okf_bundle::validate::entries(path, limits).map_err(from_bundle)?;
    let mut z = ZipArchive::new(
        fs::File::open(path).map_err(|e| refuse(Code::InvalidArchive, e.to_string()))?,
    )
    .map_err(|e| refuse(Code::InvalidArchive, e.to_string()))?;
    // El perfil se decide antes que el resto: un bundle válido de un perfil anterior es
    // incompatible, no corrupto.
    let document = read_frontmatter(&mut z, "documento.md")?;
    let profile = document
        .get("profile_version")
        .and_then(YamlValue::as_str)
        .unwrap_or_default()
        .to_owned();
    if !PROFILES.contains(&profile.as_str()) {
        let shown = if profile.is_empty() {
            "sin versión".to_owned()
        } else {
            profile.chars().take(32).collect()
        };
        return Err(refuse(
            Code::UnsupportedProfile,
            format!(
                "perfil {shown} no admitido; el segmentador admite {}",
                PROFILES.join(", ")
            ),
        ));
    }
    drop(z);
    okf_bundle::validate::bundle(path, &NoFormatChecks).map_err(from_bundle)?;
    let mut z = ZipArchive::new(
        fs::File::open(path).map_err(|e| refuse(Code::InvalidArchive, e.to_string()))?,
    )
    .map_err(|e| refuse(Code::InvalidArchive, e.to_string()))?;
    check_schema(&mut z, &profile)?;
    let report = read_frontmatter(&mut z, "conversion-report.md")?;
    let status = report
        .get("status")
        .and_then(YamlValue::as_str)
        .unwrap_or_default()
        .to_owned();
    if status != "complete" && status != "partial" {
        return Err(refuse(
            Code::InvalidBundle,
            "conversion-report.md: el estado de origen no es complete ni partial",
        ));
    }
    let format = (0..z.len())
        .filter_map(|i| {
            z.name_for_index(i)
                .and_then(Result::ok)
                .map(|n| n.into_owned())
        })
        .find_map(|n| {
            n.strip_prefix("references/original.")
                .and_then(Format::from_extension)
        })
        .ok_or_else(|| refuse(Code::UnsupportedFormat, "original no admitido"))?;
    Ok(Admitted {
        profile,
        format,
        status,
    })
}

fn read_frontmatter(z: &mut ZipArchive<fs::File>, name: &str) -> Result<YamlValue, Refusal> {
    markdown::read_text(z, name)
        .and_then(|md| markdown::frontmatter(&md))
        .map_err(|e| refuse(Code::InvalidBundle, format!("{name}: {e:#}")))
}

/// Esquema del frontmatter de la versión `profile`, y el de los archivos de localizadores.
fn validators(profile: &str) -> (jsonschema::Validator, jsonschema::Validator) {
    let mut schema: Value = serde_json::from_str(SCHEMA).expect("esquema empacado legible");
    schema["$defs"]["id_profile_version"] = serde_json::json!({ "const": profile });
    let frontmatter = jsonschema::validator_for(&schema).expect("esquema empacado válido");
    schema["oneOf"] = serde_json::json!([{ "$ref": "#/$defs/blockSpansFile" }]);
    let spans = jsonschema::validator_for(&schema).expect("esquema empacado válido");
    (frontmatter, spans)
}

/// Frontmatter de `documento.md`, del informe y de cada concepto, y cada archivo
/// `.spans.json`, frente al esquema de su versión. El diagnóstico da la ruta interna y
/// el campo, no el valor.
fn check_schema(z: &mut ZipArchive<fs::File>, profile: &str) -> Result<(), Refusal> {
    let (frontmatter, spans) = validators(profile);
    let mut names: Vec<String> = (0..z.len())
        .filter_map(|i| {
            z.name_for_index(i)
                .and_then(Result::ok)
                .map(|n| n.into_owned())
        })
        .collect();
    names.sort();
    for name in names {
        let base = name.rsplit('/').next().unwrap_or_default();
        let (validator, value) = if name.ends_with(".spans.json") {
            let text = markdown::read_text(z, &name)
                .map_err(|e| refuse(Code::InvalidBundle, format!("{name}: {e:#}")))?;
            let value: Value = serde_json::from_str(&text)
                .map_err(|_| refuse(Code::InvalidBundle, format!("{name}: no es JSON válido")))?;
            (&spans, value)
        } else if name.ends_with(".md") && base != "index.md" && base != "log.md" {
            let fm = read_frontmatter(z, &name)?;
            let value = serde_json::to_value(fm).map_err(|_| {
                refuse(
                    Code::InvalidBundle,
                    format!("{name}: frontmatter no representable"),
                )
            })?;
            (&frontmatter, value)
        } else {
            continue;
        };
        if let Some(error) = validator.iter_errors(&value).next() {
            let at = error.instance_path().to_string();
            let at = if at.is_empty() { "/".to_owned() } else { at };
            return Err(refuse(
                Code::InvalidBundle,
                format!("{name}: no cumple el esquema del perfil {profile} en {at}"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    const LIMITS: Limits = Limits {
        entries: 4096,
        entry_bytes: 128 << 20,
        total_bytes: 512 << 20,
    };

    /// Bundle de un ejemplo público, el mismo ZIP que publica la API.
    fn bundle(dir: &Path, example: &str) -> std::path::PathBuf {
        okf_microservice::convert_for_tests(&Path::new("../../examples").join(example), dir)
            .unwrap()
    }

    /// Copia `src` en `dst` cambiando el texto de las entradas que indica `edit`.
    fn rewrite(src: &Path, dst: &Path, edit: impl Fn(&str, String) -> String) {
        let mut original = ZipArchive::new(fs::File::open(src).unwrap()).unwrap();
        let mut out = zip::ZipWriter::new(fs::File::create(dst).unwrap());
        for i in 0..original.len() {
            let mut entry = original.by_index(i).unwrap();
            let name = entry.name().unwrap().into_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            if name.ends_with(".md") || name.ends_with(".json") {
                bytes = edit(&name, String::from_utf8(bytes).unwrap()).into_bytes();
            }
            out.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            out.write_all(&bytes).unwrap();
        }
        out.finish().unwrap();
    }

    #[test]
    fn public_examples_of_every_format_are_admitted() {
        let tmp = tempfile::tempdir().unwrap();
        for (i, (example, format)) in [
            ("docx/muestras/formato_directo.docx", Format::Docx),
            ("pdf/muestras/breve.pdf", Format::Pdf),
            ("pptx/simple.pptx", Format::Pptx),
            ("xlsx/muestras/libro_con_perdidas.xlsx", Format::Xlsx),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = tmp.path().join(i.to_string());
            fs::create_dir(&dir).unwrap();
            let admitted =
                admit(&bundle(&dir, example), LIMITS).unwrap_or_else(|e| panic!("{example}: {e}"));
            assert_eq!(admitted.profile, "1.28.0");
            assert_eq!(admitted.format, format);
            assert!(["complete", "partial"].contains(&admitted.status.as_str()));
        }
    }

    #[test]
    fn each_refusal_has_its_code() {
        let tmp = tempfile::tempdir().unwrap();
        let good = bundle(tmp.path(), "docx/muestras/formato_directo.docx");
        let refused = |label: &str, edit: &dyn Fn(&str, String) -> String| {
            let bad = tmp.path().join(format!("{label}.zip"));
            rewrite(&good, &bad, edit);
            admit(&bad, LIMITS).unwrap_err()
        };
        let profile = |v: &'static str| {
            move |n: &str, t: String| {
                if n == "documento.md" || n == "conversion-report.md" {
                    t.replace(
                        "profile_version: \"1.28.0\"",
                        &format!("profile_version: \"{v}\""),
                    )
                } else {
                    t
                }
            }
        };
        // Un perfil anterior válido para el productor es incompatible, no corrupto.
        for v in ["1.23.0", "1.0.0", "9.9.9"] {
            assert_eq!(
                refused(v, &profile(v)).code,
                Code::UnsupportedProfile,
                "{v}"
            );
        }
        // Un perfil admitido anterior al actual se valida con su propio esquema: pasa el
        // esquema, y el conversion_id, calculado con 1.28.0, ya no corresponde.
        let older = refused("1.24.0", &profile("1.24.0"));
        assert_eq!(older.code, Code::InvalidBundle);
        assert!(older.message.contains("conversion_id"), "{older}");
        // Un campo desconocido infringe el esquema; el diagnóstico no copia el valor.
        let extra = refused("extra", &|n: &str, t: String| {
            if n == "contenido/texto.md" {
                t.replacen("---\n", "---\nsecreto: \"valor privado\"\n", 1)
            } else {
                t
            }
        });
        assert_eq!(extra.code, Code::InvalidBundle);
        assert!(
            extra.message.contains("contenido/texto.md")
                && !extra.message.contains("valor privado"),
            "{extra}"
        );
        // Un localizador con un campo de más en su archivo.
        let spans = refused("spans", &|n: &str, t: String| {
            if n.ends_with(".spans.json") {
                t.replacen('{', "{\"extra\": 1, ", 1)
            } else {
                t
            }
        });
        assert_eq!(spans.code, Code::InvalidBundle);
        assert!(spans.message.contains(".spans.json"), "{spans}");
        // Huella discordante.
        let hash = refused("hash", &|n: &str, t: String| {
            if n == "conversion-report.md" {
                let line = t
                    .lines()
                    .find(|l| l.starts_with("sha256: "))
                    .unwrap()
                    .to_owned();
                t.replace(&line, &format!("sha256: \"{}\"", "0".repeat(64)))
            } else {
                t
            }
        });
        assert_eq!(hash.code, Code::InvalidBundle);
        // ZIP ilegible y límites.
        let garbage = tmp.path().join("garbage.zip");
        fs::write(&garbage, b"no es un zip").unwrap();
        assert_eq!(
            admit(&garbage, LIMITS).unwrap_err().code,
            Code::InvalidArchive
        );
        let narrow = Limits {
            entries: 2,
            ..LIMITS
        };
        assert_eq!(admit(&good, narrow).unwrap_err().code, Code::LimitExceeded);
        assert_eq!(Code::LimitExceeded.http_status(), 413);
    }

    /// Corpus de integración: los ZIP que publica la API, generados con
    /// `tools/seg_corpus.sh`. Se omite si `OKF_SEG_CORPUS` no indica su carpeta.
    #[test]
    fn the_published_corpus_is_admitted() {
        let Some(dir) = std::env::var_os("OKF_SEG_CORPUS") else {
            eprintln!("prueba omitida: OKF_SEG_CORPUS no indica el corpus de tools/seg_corpus.sh");
            return;
        };
        let dir = Path::new(&dir);
        let manifest: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
        let bundles = manifest["bundles"].as_array().unwrap();
        assert!(!bundles.is_empty());
        for b in bundles {
            let path = dir.join(b["bundle"].as_str().unwrap());
            let admitted =
                admit(&path, LIMITS).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert_eq!(admitted.status, b["status"].as_str().unwrap());
            assert_eq!(admitted.profile, b["profile_version"].as_str().unwrap());
        }
    }
}
