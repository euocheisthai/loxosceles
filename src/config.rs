use anyhow::{Context, Result, ensure};
use std::{collections::HashSet, env, path::PathBuf};

pub struct Config {
    pub token: String,
    pub owner_ids: HashSet<i64>,
    pub database: PathBuf,
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let owner_ids = required("LOXOSCELES_OWNER_IDS")?
            .split(',')
            .map(|id| {
                id.trim()
                    .parse::<i64>()
                    .context("Invalid LOXOSCELES_OWNER_IDS")
            })
            .collect::<Result<HashSet<_>>>()?;
        ensure!(
            owner_ids.iter().all(|id| *id > 0),
            "Owner IDs must be positive"
        );
        let endpoint = required("S3_ENDPOINT")?;
        let url = reqwest::Url::parse(&endpoint).context("Invalid S3_ENDPOINT")?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path().trim_matches('/').is_empty(),
            "S3_ENDPOINT must be an http(s) origin, without credentials or a path"
        );
        let prefix = env::var("S3_PREFIX")
            .unwrap_or_else(|_| "telegram".into())
            .trim_matches('/')
            .to_owned();
        ensure!(
            prefix.is_empty()
                || prefix.split('/').all(|part| {
                    !part.is_empty()
                        && part != "."
                        && part != ".."
                        && part
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"-_ .".contains(&c))
                }),
            "S3_PREFIX must contain plain path segments"
        );
        Ok(Self {
            token: required("LOXOSCELES_TOKEN")?,
            owner_ids,
            database: env::var("LOXOSCELES_DATABASE")
                .unwrap_or_else(|_| "data/loxosceles.sqlite3".into())
                .into(),
            endpoint,
            region: env::var("S3_REGION").unwrap_or_else(|_| "us-east-1".into()),
            bucket: required("S3_BUCKET")?,
            prefix,
            access_key: required("S3_ACCESS_KEY_ID")?,
            secret_key: required("S3_SECRET_ACCESS_KEY")?,
        })
    }
}

fn required(name: &str) -> Result<String> {
    let value = env::var(name).with_context(|| format!("Set {name}"))?;
    ensure!(!value.trim().is_empty(), "{name} must not be empty");
    Ok(value)
}
