//! Identidad del productor y del contrato del bundle (plan 2, C9).
use crate::output::Fields;
pub(crate) use okf_bundle::profile::PROFILE;
use serde::{Deserialize, Serialize};

pub(crate) const PACKAGE: &str = env!("CARGO_PKG_VERSION");
pub(crate) const COMMIT: &str = env!("OKF_BUILD_COMMIT");

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub(crate) struct Versions {
    /// Versión del paquete que produjo el bundle, o null antes de publicar.
    #[schema(required)]
    pub converter_version: Option<String>,
    /// Commit del conversor, `unknown` si no se conoce, o null antes de publicar.
    #[schema(required)]
    pub converter_commit: Option<String>,
    /// Versión del perfil documental del bundle, o null antes de publicar.
    #[schema(required)]
    pub profile_version: Option<String>,
}
impl Versions {
    pub(crate) fn current() -> Self {
        Self {
            converter_version: Some(PACKAGE.into()),
            converter_commit: Some(COMMIT.into()),
            profile_version: Some(PROFILE.into()),
        }
    }
    pub(crate) fn annotate(fields: Fields) -> Fields {
        fields
            .with("converter_version", PACKAGE)
            .with("converter_commit", COMMIT)
            .with("profile_version", PROFILE)
    }
    pub(crate) fn from_report(fm: &yaml_serde::Value) -> Self {
        let field = |k| {
            fm.get(k)
                .and_then(yaml_serde::Value::as_str)
                .map(str::to_owned)
        };
        Self {
            converter_version: field("converter_version"),
            converter_commit: field("converter_commit"),
            profile_version: field("profile_version"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use okf_bundle::profile::check;
    #[test]
    fn versioned_contract_rejects_mismatches_and_unknown_profiles() {
        let v = serde_json::to_string(&Versions::current()).unwrap();
        let doc: yaml_serde::Value = yaml_serde::from_str(&v).unwrap();
        check(&doc, &doc).unwrap();
        let mut report = doc.clone();
        report["converter_version"] = "999".into();
        assert!(check(&doc, &report).is_err());
        for v in [
            "1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0", "1.7.0", "1.8.0",
            "1.9.0", "1.10.0", "1.11.0", "1.12.0", "1.13.0", "1.14.0", "1.15.0", "1.16.0",
            "1.17.0",
        ] {
            let mut previous = doc.clone();
            previous["profile_version"] = v.into();
            check(&previous, &previous).unwrap();
        }
        let mut future = doc.clone();
        future["profile_version"] = "999".into();
        assert!(check(&future, &future).is_err());
        let legacy: yaml_serde::Value = yaml_serde::from_str("type: antiguo").unwrap();
        check(&legacy, &legacy).unwrap();
        assert!(check(&legacy, &doc).is_err());
    }
}
