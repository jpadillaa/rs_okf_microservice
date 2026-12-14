//! Topes de la estrategia `estructura-2` y su identidad (especificación del segmentador,
//! §3 y §4).
//!
//! Los topes se leen del entorno o de un archivo de variables, con prioridad para el
//! entorno. Un valor no entero o fuera de rango impide arrancar: una errata no debe
//! producir entregas con otros topes.
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path};

/// Versión del contrato de salida.
pub const CONTRACT_VERSION: &str = "1.0";
/// Estrategia de segmentación. Todo cambio de regla que pueda alterar texto, límites,
/// citas u orden exige una nueva.
pub const STRATEGY: &str = "estructura-2";
/// Variable del tope de un padre.
pub const PARENT_VAR: &str = "OKF_SEG_PARENT_MAX_TOKENS";
/// Variable del tope de un hijo.
pub const CHILD_VAR: &str = "OKF_SEG_CHILD_MAX_TOKENS";

/// Topes de tokens de `text` de padres e hijos.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub parent_max: usize,
    pub child_max: usize,
}

impl Default for Caps {
    fn default() -> Self {
        Caps {
            parent_max: 2000,
            child_max: 256,
        }
    }
}

impl Caps {
    /// Topes comprobados: hijo de 64 a 512 y padre de 4 × hijo a 8000.
    pub fn new(parent_max: usize, child_max: usize) -> Result<Self> {
        if !(64..=512).contains(&child_max) {
            bail!("{CHILD_VAR} debe estar entre 64 y 512");
        }
        if !(4 * child_max..=8000).contains(&parent_max) {
            bail!(
                "{PARENT_VAR} debe estar entre {} (4 × {CHILD_VAR}) y 8000",
                4 * child_max
            );
        }
        Ok(Caps {
            parent_max,
            child_max,
        })
    }

    /// Topes a partir de una consulta de variables; un valor ausente toma el defecto.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let read = |name: &str, default: usize| -> Result<usize> {
            match get(name) {
                None => Ok(default),
                Some(v) => v
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .with_context(|| format!("{name} debe ser un entero")),
            }
        };
        let d = Caps::default();
        Caps::new(
            read(PARENT_VAR, d.parent_max)?,
            read(CHILD_VAR, d.child_max)?,
        )
    }

    /// Topes del entorno o del archivo de variables (ver [`Vars`]).
    pub fn from_env(env_file: Option<&Path>) -> Result<Self> {
        let vars = Vars::load(env_file)?;
        Caps::from_lookup(|name| vars.get(name))
    }

    /// Objetivo de un padre: ⌊3 × tope / 4⌋.
    pub fn parent_target(&self) -> usize {
        3 * self.parent_max / 4
    }

    /// Objetivo de un hijo: ⌊4 × tope / 5⌋.
    pub fn child_target(&self) -> usize {
        4 * self.child_max / 5
    }

    /// Mínimo de un hijo: ⌊tope / 4⌋.
    pub fn child_min(&self) -> usize {
        self.child_max / 4
    }

    /// Límite del contexto de `embed_text`, con sus dos LF finales: ⌊tope del hijo / 2⌋.
    pub fn context_max(&self) -> usize {
        self.child_max / 2
    }

    /// `strategy_sha256` de la especificación, §3.
    pub fn strategy_sha256(&self) -> String {
        sha256(
            format!(
                "okf-strategy-v1\n{STRATEGY}\nparent_max_tokens={}\nchild_max_tokens={}",
                self.parent_max, self.child_max
            )
            .as_bytes(),
        )
    }
}

/// Variables de configuración: el entorno y, debajo, el archivo de variables:
/// `env_file` si se indica (debe existir) o `.env` del directorio actual si existe.
#[derive(Debug, Default)]
pub struct Vars {
    file: HashMap<String, String>,
}

impl Vars {
    pub fn load(env_file: Option<&Path>) -> Result<Self> {
        let mut file = HashMap::new();
        let path = env_file.unwrap_or(Path::new(".env"));
        if env_file.is_some() || path.exists() {
            let entries = dotenvy::from_path_iter(path).with_context(|| {
                format!("no se pudo leer el archivo de variables {}", path.display())
            })?;
            for entry in entries {
                let (k, v) = entry.context("archivo de variables ilegible")?;
                file.insert(k, v);
            }
        }
        Ok(Vars { file })
    }

    /// Valor de `name`; el entorno tiene prioridad.
    pub fn get(&self, name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .or_else(|| self.file.get(name).cloned())
    }

    /// Entero positivo de `name`, o `default` si falta. Un valor no entero o cero
    /// impide arrancar.
    pub fn number(&self, name: &str, default: u64) -> Result<u64> {
        match self.get(name) {
            None => Ok(default),
            Some(v) => match v.trim().parse::<u64>() {
                Ok(n) if n > 0 => Ok(n),
                _ => bail!("{name} debe ser un entero positivo"),
            },
        }
    }
}

/// SHA-256 en hexadecimal minúsculo.
pub fn sha256(bytes: &[u8]) -> String {
    okf_bundle::markdown::hex(&Sha256::digest(bytes))
}

/// `result_id` de la especificación, §3.
pub fn result_id(strategy_sha256: &str, bundle_sha256: &str) -> String {
    sha256(format!("okf-segmentation-v1\n{strategy_sha256}\n{bundle_sha256}").as_bytes())
}

/// `parent_id` de la especificación, §3.
pub fn parent_id(strategy_sha256: &str, unit_id: &str, ordinal: usize) -> String {
    sha256(format!("okf-parent-v1\n{strategy_sha256}\n{unit_id}\n{ordinal}").as_bytes())
}

/// `chunk_id` de la especificación, §3.
pub fn chunk_id(strategy_sha256: &str, unit_id: &str, ordinal: usize, text: &str) -> String {
    sha256(format!("okf-chunk-v1\n{strategy_sha256}\n{unit_id}\n{ordinal}\n{text}").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(pairs: &[(&str, &str)]) -> Result<Caps> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Caps::from_lookup(|n| map.get(n).cloned())
    }

    #[test]
    fn defaults_and_derived_values() {
        let c = lookup(&[]).unwrap();
        assert_eq!(c, Caps::default());
        assert_eq!(
            (
                c.parent_target(),
                c.child_target(),
                c.child_min(),
                c.context_max()
            ),
            (1500, 204, 64, 128)
        );
        assert_eq!(
            c.strategy_sha256(),
            "33dc077e05dd6c36ed9a20b757903e9ae57326e035ea0bc54849eca16e881cbd"
        );
    }

    /// Identificadores del ejemplo de la especificación, §2.
    #[test]
    fn identifiers_of_the_specification_example() {
        let strategy = Caps::default().strategy_sha256();
        let unit = "90391b29e50ccedf705564393c6798c9a8a70c5834e015614f527553fea4ffb7/contenido/seccion-001.md";
        let text = "Este informe describe la migración ficticia de un sistema de inventario a una nueva plataforma. Todos los nombres, cifras y fechas son artificiales y solo sirven para probar la conversión de documentos.";
        assert_eq!(
            parent_id(&strategy, unit, 1),
            "2225cdf771bad47428f318b58397fddc3cc1ed4e746a0d24a3be5927cae72a81"
        );
        assert_eq!(
            chunk_id(&strategy, unit, 1, text),
            "e5d5cc4d0cba367eb2dc143be30515a07828b0454d180c8ee4b3aef85bed7ccb"
        );
    }

    #[test]
    fn out_of_range_or_non_integer_values_refuse_to_start() {
        for pairs in [
            &[(CHILD_VAR, "63")][..],
            &[(CHILD_VAR, "513")],
            &[(CHILD_VAR, "256.0")],
            &[(CHILD_VAR, "abc")],
            &[(PARENT_VAR, "1023")],
            &[(PARENT_VAR, "8001")],
            &[(PARENT_VAR, "-1")],
            &[(PARENT_VAR, "1000"), (CHILD_VAR, "256")],
        ] {
            assert!(lookup(pairs).is_err(), "{pairs:?}");
        }
        for pairs in [
            &[(CHILD_VAR, "64"), (PARENT_VAR, "256")][..],
            &[(CHILD_VAR, "512"), (PARENT_VAR, "8000")],
            &[(CHILD_VAR, "128"), (PARENT_VAR, "1000")],
        ] {
            assert!(lookup(pairs).is_ok(), "{pairs:?}");
        }
    }

    #[test]
    fn caps_from_an_env_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seg.env");
        std::fs::write(&path, format!("{PARENT_VAR}=1000\n{CHILD_VAR}=128\n")).unwrap();
        // Las variables de la prueba no existen en el entorno de la CI.
        if std::env::var_os(PARENT_VAR).is_none() && std::env::var_os(CHILD_VAR).is_none() {
            let caps = Caps::from_env(Some(&path)).unwrap();
            assert_eq!(caps, Caps::new(1000, 128).unwrap());
            assert_ne!(caps.strategy_sha256(), Caps::default().strategy_sha256());
        }
        assert!(Caps::from_env(Some(&dir.path().join("falta.env"))).is_err());
    }
}
