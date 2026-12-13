//! Contrato del bundle OKF compartido por el conversor y el segmentador (plan 5, SEG1):
//! formatos, perfil, configuración, identidades, relaciones, localizadores y validación
//! del contenedor. Las comprobaciones que releen el original con los lectores de cada
//! formato las aporta quien llama, mediante [`FormatChecks`].
pub mod error;
pub mod format;
pub mod identity;
pub mod markdown;
pub mod profile;
pub mod relations;
pub mod settings;
pub mod validate;

pub use error::{Cause, Rejection, cause};
pub use format::Format;
pub use validate::{FormatChecks, Limits, NoFormatChecks};
