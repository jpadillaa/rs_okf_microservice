//! Formatos de original admitidos en un bundle.
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Pptx,
    Docx,
    Xlsx,
    Pdf,
}

impl Format {
    pub const ALL: &[Format] = &[Format::Pptx, Format::Docx, Format::Xlsx, Format::Pdf];

    pub fn extension(self) -> &'static str {
        match self {
            Format::Pptx => "pptx",
            Format::Docx => "docx",
            Format::Xlsx => "xlsx",
            Format::Pdf => "pdf",
        }
    }
    pub fn from_extension(ext: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|f| f.extension().eq_ignore_ascii_case(ext))
    }
    pub fn from_filename(name: &str) -> Option<Self> {
        Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(Self::from_extension)
    }
    /// Ruta del original dentro del bundle.
    pub fn original_entry(self) -> String {
        format!("references/original.{}", self.extension())
    }
}
