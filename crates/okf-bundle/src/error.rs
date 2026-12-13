//! Causa tipada del rechazo de un bundle. El mensaje es el mismo que da el validador del
//! productor; la causa permite a un consumidor, como la admisión del segmentador,
//! responder sin interpretar el texto.
use std::fmt;

/// Motivo por el que un bundle no se admite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// El archivo no es un ZIP legible o una entrada no se puede leer entera.
    UnreadableZip,
    /// Una entrada, el tamaño expandido o el número de entradas superan los límites.
    LimitExceeded,
    /// Ruta absoluta, con `..`, repetida o enlace simbólico.
    UnsafeEntry,
    /// El perfil o la versión OKF declarados no son de los admitidos.
    UnsupportedProfile,
    /// El original incluido no es de un formato admitido o no es único.
    UnsupportedFormat,
    /// La huella SHA-256 declarada no coincide con el original incluido.
    HashMismatch,
    /// Un localizador, su archivo `.spans.json` o un marcador de pasaje no son coherentes.
    InvalidLocator,
    /// Cualquier otra regla del perfil.
    Invalid,
}

impl Cause {
    /// Código estable en `snake_case`.
    pub fn code(self) -> &'static str {
        match self {
            Cause::UnreadableZip => "unreadable_zip",
            Cause::LimitExceeded => "limit_exceeded",
            Cause::UnsafeEntry => "unsafe_entry",
            Cause::UnsupportedProfile => "unsupported_profile",
            Cause::UnsupportedFormat => "unsupported_format",
            Cause::HashMismatch => "hash_mismatch",
            Cause::InvalidLocator => "invalid_locator",
            Cause::Invalid => "invalid_bundle",
        }
    }
}

/// Rechazo con su causa y el mensaje del validador.
#[derive(Debug)]
pub struct Rejection {
    pub cause: Cause,
    pub message: String,
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Rejection {}

/// Error de `anyhow` con causa tipada.
pub fn rejection(cause: Cause, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Rejection {
        cause,
        message: message.into(),
    })
}

/// Causa de un error devuelto por la validación: la del primer rechazo tipado de la
/// cadena o, si no lo hay, una regla del perfil.
pub fn cause(error: &anyhow::Error) -> Cause {
    error
        .chain()
        .find_map(|e| e.downcast_ref::<Rejection>())
        .map_or(Cause::Invalid, |r| r.cause)
}

/// Devuelve un rechazo tipado, como `anyhow::bail!`.
#[macro_export]
macro_rules! reject {
    ($cause:expr, $($arg:tt)*) => {
        return Err($crate::error::rejection($cause, format!($($arg)*)))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_cause_has_its_own_code_and_survives_context() {
        let all = [
            Cause::UnreadableZip,
            Cause::LimitExceeded,
            Cause::UnsafeEntry,
            Cause::UnsupportedProfile,
            Cause::UnsupportedFormat,
            Cause::HashMismatch,
            Cause::InvalidLocator,
            Cause::Invalid,
        ];
        let codes: std::collections::HashSet<_> = all.iter().map(|c| c.code()).collect();
        assert_eq!(codes.len(), all.len());
        let error = rejection(Cause::HashMismatch, "huella").context("al validar");
        assert_eq!(cause(&error), Cause::HashMismatch);
        assert_eq!(cause(&anyhow::anyhow!("otra regla")), Cause::Invalid);
    }
}
