//! Formatos de entrada admitidos y su adaptador. Cada formato convierte un original
//! en un bundle y añade sus propias comprobaciones al validador común.
use crate::output::Built;
use crate::worker::{Config, Rejected};
use anyhow::Result;
use std::{collections::HashSet, fs, path::Path, time::Instant};
use zip::ZipArchive;

pub(crate) use okf_bundle::Format;

/// Adaptador de cada formato: convierte el original en un bundle.
pub(crate) trait Convert {
    /// Convierte el original en el directorio del intento; devuelve el bundle validado,
    /// su estado y la duración de sus etapas.
    fn convert(
        self,
        cfg: &Config,
        bytes: &[u8],
        filename: &str,
        source: &crate::identity::Source,
        dir: &Path,
    ) -> Result<Built>;
}

impl Convert for Format {
    fn convert(
        self,
        cfg: &Config,
        bytes: &[u8],
        filename: &str,
        source: &crate::identity::Source,
        dir: &Path,
    ) -> Result<Built> {
        let started = Instant::now();
        let mut built = match self {
            Format::Pptx => crate::pptx::convert(cfg, bytes, filename, source, dir),
            Format::Docx => crate::docx::convert(cfg, bytes, filename, source, dir),
            Format::Xlsx => crate::xlsx::convert(cfg, bytes, filename, source, dir),
            Format::Pdf => crate::pdf::convert(cfg, bytes, filename, source, dir),
        }?;
        let s = &mut built.stages;
        let total = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        s.read_ms = total.saturating_sub(s.assemble_ms + s.validate_ms);
        Ok(built)
    }
}

/// Comprobaciones propias de cada formato sobre un bundle que ya superó las comunes de
/// `okf_bundle`: releen el original con los lectores del adaptador.
pub(crate) struct Adapters;

impl okf_bundle::FormatChecks for Adapters {
    fn check(
        &self,
        format: Format,
        z: &mut ZipArchive<fs::File>,
        names: &HashSet<String>,
        original: &[u8],
    ) -> Result<()> {
        match format {
            Format::Pptx => crate::pptx::validate(z, names, original),
            Format::Docx => crate::docx::validate(z, names, original),
            Format::Xlsx => crate::xlsx::validate(z, names, original),
            Format::Pdf => crate::pdf::validate(z, names, original),
        }
    }
}

/// Formato de un original o rechazo permanente si no está admitido.
pub(crate) fn require(filename: &str) -> Result<Format> {
    Format::from_filename(filename)
        .ok_or_else(|| Rejected(format!("formato no admitido: {filename}; {}", supported())).into())
}

/// Texto para el usuario con las extensiones admitidas.
pub(crate) fn supported() -> String {
    let list: Vec<String> = Format::ALL
        .iter()
        .map(|f| format!(".{}", f.extension()))
        .collect();
    format!("esta entrega acepta {}", list.join(", "))
}
