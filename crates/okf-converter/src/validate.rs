//! Validación independiente de un ZIP o directorio, sin extraer entradas no confiables.
use anyhow::{Result, bail};
use std::{fs, path::Path};

pub(crate) use okf_bundle::validate::safe_name;

/// Valida un bundle ZIP o un directorio, que se empaqueta antes, con los límites
/// configurados del contenedor y las comprobaciones de cada adaptador.
pub(crate) fn path(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        bail!("el bundle no puede ser un enlace simbólico")
    }
    if path.is_dir() {
        let tmp = tempfile::tempdir()?;
        let packed = tmp.path().join("bundle.zip");
        crate::output::pack_directory(path, &packed)?;
        return self::path(&packed);
    }
    let limits = crate::ooxml::limits();
    let limits = okf_bundle::Limits {
        entries: limits.entries,
        entry_bytes: limits.entry_bytes(),
        total_bytes: limits.total_mb.saturating_mul(1024 * 1024),
    };
    okf_bundle::validate::container(path, limits, &crate::format::Adapters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bundle::hex,
        format::{Convert, Format},
        worker::Config,
    };
    use sha2::{Digest, Sha256};

    #[test]
    fn all_examples_validate_as_zip_and_directory_and_reject_edits() {
        for doc in crate::golden::documents() {
            let tmp = tempfile::tempdir().unwrap();
            let bytes = fs::read(&doc).unwrap();
            let filename = doc.file_name().unwrap().to_str().unwrap();
            let built = Format::from_filename(filename)
                .unwrap()
                .convert(
                    &Config::default(),
                    &bytes,
                    filename,
                    &crate::identity::Source::new(&hex(&Sha256::digest(&bytes))),
                    tmp.path(),
                )
                .unwrap();
            path(&built.path).unwrap();
            let tree = tmp.path().join("tree");
            let mut zip = zip::ZipArchive::new(fs::File::open(&built.path).unwrap()).unwrap();
            for i in 0..zip.len() {
                let mut e = zip.by_index(i).unwrap();
                let target = tree.join(e.name().unwrap().as_ref());
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::io::copy(&mut e, &mut fs::File::create(target).unwrap()).unwrap();
            }
            path(&tree).unwrap_or_else(|e| panic!("{}: {e:#}", doc.display()));
            fs::write(tree.join("contenido/index.md"), "- [Ausente](ausente.md)\n").unwrap();
            assert!(
                path(&tree).is_err(),
                "{}: acepta enlace roto",
                doc.display()
            );
        }
    }

    #[test]
    fn directory_symlinks_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("tree");
        fs::create_dir(&tree).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", tree.join("outside")).unwrap();
        assert!(path(&tree).unwrap_err().to_string().contains("regular"));
        assert!(!safe_name("../outside") && !safe_name("/etc/passwd") && !safe_name("a/../b"));
    }

    /// Cambio de una entrada del bundle: nuevo nombre y contenido, o `None` para omitirla.
    type Edit = Box<dyn Fn(&str, Vec<u8>) -> Option<(String, Vec<u8>)>>;

    /// Reescribe un bundle aplicando `edit` a cada entrada; `None` la omite.
    fn rewrite(src: &Path, dst: &Path, edit: impl Fn(&str, Vec<u8>) -> Option<(String, Vec<u8>)>) {
        use std::io::Read;
        let mut original = zip::ZipArchive::new(fs::File::open(src).unwrap()).unwrap();
        let mut out = zip::ZipWriter::new(fs::File::create(dst).unwrap());
        for i in 0..original.len() {
            let mut entry = original.by_index(i).unwrap();
            let name = entry.name().unwrap().into_owned();
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            if let Some((name, content)) = edit(&name, content) {
                crate::bundle::write_zip_file(&mut out, &name, &content).unwrap();
            }
        }
        out.finish().unwrap();
    }

    /// Cada rechazo del contrato llega con su causa tipada (plan 5, SEG1), y el mensaje
    /// es el mismo que da el comando `validate`.
    #[test]
    fn rejections_carry_their_typed_cause() {
        use okf_bundle::{Cause, Limits, NoFormatChecks, cause};
        let tmp = tempfile::tempdir().unwrap();
        let doc = Path::new("../../examples/docx/muestras/formato_directo.docx");
        let bytes = fs::read(doc).unwrap();
        let good = Format::Docx
            .convert(
                &Config::default(),
                &bytes,
                "formato_directo.docx",
                &crate::identity::Source::new(&hex(&Sha256::digest(&bytes))),
                tmp.path(),
            )
            .unwrap()
            .path;
        path(&good).unwrap();
        let wide = Limits {
            entries: 4096,
            entry_bytes: 1 << 30,
            total_bytes: 1 << 30,
        };
        okf_bundle::validate::container(&good, wide, &NoFormatChecks).unwrap();
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        let cases: Vec<(&str, Cause, Edit)> = vec![
            (
                "unsafe",
                Cause::UnsafeEntry,
                Box::new(|n, b| {
                    Some((
                        if n == "index.md" {
                            "a/../index.md".into()
                        } else {
                            n.into()
                        },
                        b,
                    ))
                }),
            ),
            (
                "profile",
                Cause::UnsupportedProfile,
                Box::new(move |n, b| {
                    let b = if n == "documento.md" || n == "conversion-report.md" {
                        text(b)
                            .replace("profile_version: \"1.28.0\"", "profile_version: \"9.9.9\"")
                            .into_bytes()
                    } else {
                        b
                    };
                    Some((n.into(), b))
                }),
            ),
            (
                "format",
                Cause::UnsupportedFormat,
                Box::new(|n, b| {
                    let n = n.replace("original.docx", "original.txt");
                    Some((n, b))
                }),
            ),
            (
                "hash",
                Cause::HashMismatch,
                Box::new(move |n, b| {
                    let b = if n == "conversion-report.md" {
                        let t = text(b);
                        let line = t
                            .lines()
                            .find(|l| l.starts_with("sha256: "))
                            .unwrap()
                            .to_owned();
                        t.replace(&line, &format!("sha256: \"{}\"", "0".repeat(64)))
                            .into_bytes()
                    } else {
                        b
                    };
                    Some((n.into(), b))
                }),
            ),
            (
                "locator",
                Cause::InvalidLocator,
                Box::new(move |n, b| {
                    let b = if n.ends_with(".spans.json") {
                        text(b)
                            .replacen("\"concept\": \"", "\"concept\": \"otro/", 1)
                            .into_bytes()
                    } else {
                        b
                    };
                    Some((n.into(), b))
                }),
            ),
        ];
        for (label, expected, edit) in cases {
            let bad = tmp.path().join(format!("{label}.zip"));
            rewrite(&good, &bad, edit);
            let error = path(&bad).unwrap_err();
            assert_eq!(cause(&error), expected, "{label}: {error:#}");
        }
        let garbage = tmp.path().join("garbage.zip");
        fs::write(&garbage, b"no es un zip").unwrap();
        assert_eq!(cause(&path(&garbage).unwrap_err()), Cause::UnreadableZip);
        let narrow = Limits { entries: 2, ..wide };
        let error = okf_bundle::validate::container(&good, narrow, &NoFormatChecks).unwrap_err();
        assert_eq!(cause(&error), Cause::LimitExceeded);
        // Una regla del perfil sin causa propia.
        let bad = tmp.path().join("type.zip");
        rewrite(&good, &bad, |n, b| {
            let b = if n == "contenido/texto.md" {
                String::from_utf8(b)
                    .unwrap()
                    .replacen("type: ", "tipo: ", 1)
                    .into_bytes()
            } else {
                b
            };
            Some((n.into(), b))
        });
        assert_eq!(cause(&path(&bad).unwrap_err()), Cause::Invalid);
    }
}
