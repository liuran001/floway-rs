//! Process configuration, read from the same environment variables as the
//! Node target with the same defaults.

use std::path::PathBuf;

use anyhow::bail;
use floway_platform::Env;

#[derive(Debug, Clone)]
pub struct Config {
    /// `FLOWAY_FILES_DIR`, default `./data/files`.
    pub files_dir: PathBuf,
    /// `FLOWAY_DB_PATH`, default `./data/floway.db`.
    pub db_path: PathBuf,
    /// `FLOWAY_MIGRATIONS_DIR`; unset means the corpus compiled in.
    pub migrations_dir: Option<PathBuf>,
    /// `FLOWAY_WEB_DIST_DIR`; unset means the dashboard compiled in.
    pub web_dist_dir: Option<PathBuf>,
    /// `HOST`, default `127.0.0.1`.
    pub host: String,
    /// `PORT`, default `8788`.
    pub port: u16,
    /// `NODE_ENV == "production"`.
    pub production: bool,
    /// `ADMIN_KEY` is set to a non-empty value.
    pub has_admin_key: bool,
    /// `RUNTIME_LOCATION`, upper-cased, default `LOCAL`.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "consumed once scheduled maintenance is ported")
    )]
    pub scheduled_runtime_location: String,
}

impl Config {
    pub fn from_env(env: &Env) -> anyhow::Result<Self> {
        let port_raw = env.optional("PORT", "8788")?;
        let location = env.optional("RUNTIME_LOCATION", "LOCAL")?.to_uppercase();
        Ok(Self {
            files_dir: env.optional("FLOWAY_FILES_DIR", "./data/files")?.into(),
            db_path: env.optional("FLOWAY_DB_PATH", "./data/floway.db")?.into(),
            migrations_dir: env.get("FLOWAY_MIGRATIONS_DIR")?.map(PathBuf::from),
            web_dist_dir: env.get("FLOWAY_WEB_DIST_DIR")?.map(PathBuf::from),
            host: env.optional("HOST", "127.0.0.1")?,
            port: parse_port(&port_raw)?,
            production: env.get("NODE_ENV")?.as_deref() == Some("production"),
            has_admin_key: env.get("ADMIN_KEY")?.is_some_and(|key| !key.is_empty()),
            scheduled_runtime_location: if location.is_empty() {
                "LOCAL".to_owned()
            } else {
                location
            },
        })
    }
}

/// `Number(PORT)` as `server.listen` receives it: surrounding whitespace is
/// ignored and an empty value means port 0 (any free port). Anything that is
/// not a valid port is refused at startup instead of failing inside listen.
fn parse_port(raw: &str) -> anyhow::Result<u16> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    match trimmed.parse::<u16>() {
        Ok(port) => Ok(port),
        Err(_) => bail!("PORT must be an integer between 0 and 65535, got {raw:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_node_target() {
        let config = Config::from_env(&Env::from_map::<_, &str, &str>([])).unwrap();
        assert_eq!(config.files_dir, PathBuf::from("./data/files"));
        assert_eq!(config.db_path, PathBuf::from("./data/floway.db"));
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.port, 8788);
        assert!(!config.production);
        assert!(!config.has_admin_key);
        assert_eq!(config.scheduled_runtime_location, "LOCAL");
        assert!(config.migrations_dir.is_none());
    }

    #[test]
    fn reads_overrides() {
        let config = Config::from_env(&Env::from_map([
            ("PORT", " 9000 "),
            ("NODE_ENV", "production"),
            ("ADMIN_KEY", ""),
            ("RUNTIME_LOCATION", "hkg"),
        ]))
        .unwrap();
        assert_eq!(config.port, 9000);
        assert!(config.production);
        assert!(!config.has_admin_key, "an empty ADMIN_KEY counts as missing");
        assert_eq!(config.scheduled_runtime_location, "HKG");
    }

    #[test]
    fn rejects_invalid_port() {
        assert!(Config::from_env(&Env::from_map([("PORT", "http")])).is_err());
        assert!(Config::from_env(&Env::from_map([("PORT", "70000")])).is_err());
    }
}
