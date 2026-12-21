//! Environment lookup with the same semantics as `getEnvOptional` in
//! `libs/platform/src/env.ts`: an unset variable falls back to the default,
//! while a variable set to the empty string stays empty.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::sync::Arc;

/// A variable that is set but is not valid Unicode. Node exposes such values
/// lossily through `process.env`; Floway refuses them instead of silently
/// reading a different value than the operator wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvError {
    pub name: String,
    pub raw: OsString,
}

impl fmt::Display for EnvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "environment variable {} is not valid UTF-8: {:?}",
            self.name, self.raw
        )
    }
}

impl std::error::Error for EnvError {}

type Lookup = dyn Fn(&str) -> Result<Option<String>, EnvError> + Send + Sync;

/// Read-only view of the process environment.
#[derive(Clone)]
pub struct Env {
    lookup: Arc<Lookup>,
}

impl fmt::Debug for Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Env").finish_non_exhaustive()
    }
}

impl Env {
    /// The live process environment.
    pub fn process() -> Self {
        Self {
            lookup: Arc::new(|name| match std::env::var_os(name) {
                None => Ok(None),
                Some(raw) => raw.into_string().map(Some).map_err(|raw| EnvError {
                    name: name.to_owned(),
                    raw,
                }),
            }),
        }
    }

    /// A fixed environment, for tests and embedding.
    pub fn from_map<I, K, V>(vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let vars: HashMap<String, String> = vars.into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        Self {
            lookup: Arc::new(move |name| Ok(vars.get(name).cloned())),
        }
    }

    /// The variable's value, or `None` when it is unset.
    pub fn get(&self, name: &str) -> Result<Option<String>, EnvError> {
        (self.lookup)(name)
    }

    /// `getEnvOptional(name, default)`: unset falls back, empty stays empty.
    pub fn optional(&self, name: &str, default: &str) -> Result<String, EnvError> {
        Ok(self.get(name)?.unwrap_or_else(|| default.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_falls_back_and_empty_stays_empty() {
        let env = Env::from_map([("EMPTY", "")]);
        assert_eq!(env.optional("MISSING", "dflt").unwrap(), "dflt");
        assert_eq!(env.optional("EMPTY", "dflt").unwrap(), "");
    }
}
