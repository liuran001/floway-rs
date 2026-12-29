//! Process configuration, read from the same environment variables as the
//! Node target with the same defaults.

use std::path::PathBuf;

use anyhow::bail;
use floway_gateway_repo::JournalMode;
use floway_platform::Env;

#[derive(Clone)]
pub struct Config {
    /// `FLOWAY_FILES_DIR`, default `./data/files`.
    pub files_dir: PathBuf,
    /// `FLOWAY_DB_PATH`, default `./data/floway.db`.
    pub db_path: PathBuf,
    /// `FLOWAY_SQLITE_JOURNAL_MODE`, `wal` or `delete`; unset means that of the
    /// file. Of this server only.
    pub journal_mode: Option<JournalMode>,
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
    /// `ADMIN_KEY`; an empty value counts as missing.
    pub admin_key: Option<String>,
    /// `RUNTIME_LOCATION`, upper-cased, default `LOCAL`.
    pub runtime_location: String,
}

impl Config {
    pub fn from_env(env: &Env) -> anyhow::Result<Self> {
        let port_raw = env.optional("PORT", "8788")?;
        let location = env.optional("RUNTIME_LOCATION", "LOCAL")?.to_uppercase();
        Ok(Self {
            files_dir: env.optional("FLOWAY_FILES_DIR", "./data/files")?.into(),
            db_path: env.optional("FLOWAY_DB_PATH", "./data/floway.db")?.into(),
            journal_mode: parse_journal_mode(env.get("FLOWAY_SQLITE_JOURNAL_MODE")?.as_deref())?,
            migrations_dir: env.get("FLOWAY_MIGRATIONS_DIR")?.map(PathBuf::from),
            web_dist_dir: env.get("FLOWAY_WEB_DIST_DIR")?.map(PathBuf::from),
            host: env.optional("HOST", "127.0.0.1")?,
            port: parse_port(&port_raw)?,
            production: env.get("NODE_ENV")?.as_deref() == Some("production"),
            admin_key: env.get("ADMIN_KEY")?.filter(|key| !key.is_empty()),
            runtime_location: if location.is_empty() {
                "LOCAL".to_owned()
            } else {
                location
            },
        })
    }
}

fn parse_journal_mode(raw: Option<&str>) -> anyhow::Result<Option<JournalMode>> {
    let Some(name) = raw.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    match JournalMode::from_name(name) {
        Some(mode) => Ok(Some(mode)),
        None => bail!("FLOWAY_SQLITE_JOURNAL_MODE must be wal or delete, got {name:?}"),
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
        assert!(config.admin_key.is_none());
        assert_eq!(config.runtime_location, "LOCAL");
        assert!(config.migrations_dir.is_none());
        assert!(config.journal_mode.is_none());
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
        assert!(config.admin_key.is_none(), "an empty ADMIN_KEY counts as missing");
        assert_eq!(config.runtime_location, "HKG");
    }

    #[test]
    fn reads_the_journal_mode() {
        let of = |mode| Config::from_env(&Env::from_map([("FLOWAY_SQLITE_JOURNAL_MODE", mode)]));
        assert_eq!(of("WAL").unwrap().journal_mode, Some(JournalMode::Wal));
        assert_eq!(of("delete").unwrap().journal_mode, Some(JournalMode::Delete));
        assert_eq!(of("").unwrap().journal_mode, None);
        assert!(of("off").is_err());
    }

    #[test]
    fn rejects_invalid_port() {
        assert!(Config::from_env(&Env::from_map([("PORT", "http")])).is_err());
        assert!(Config::from_env(&Env::from_map([("PORT", "70000")])).is_err());
    }
}
