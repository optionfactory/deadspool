use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub smtp: SmtpConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    /// Static bearer token (`Authorization: Bearer <token>`) required on `/api/*`, with or without `login`; with
    /// `login`, a signed-in session is accepted as well.
    pub api_token: Option<String>,
    /// Without it, the UI and API are open to anyone who reaches the HTTP port.
    pub login: Option<oidc_login::Config>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("smtp", &self.smtp)
            .field("http", &self.http)
            .field("storage", &self.storage)
            .field("api_token", &self.api_token.as_ref().map(|_| "[REDACTED]"))
            .field("login", &self.login)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmtpConfig {
    #[serde(default = "default_smtp_address")]
    pub address: String,
    #[serde(default = "default_smtp_domain")]
    pub domain: String,
    #[serde(default = "default_max_message_bytes")]
    pub max_message_bytes: usize,
    #[serde(default = "default_max_recipients")]
    pub max_recipients: usize,
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub credentials: Vec<SmtpCredential>,
    pub tls: Option<SmtpTlsConfig>,
}

impl Default for SmtpConfig {
    fn default() -> Self {
        Self {
            address: default_smtp_address(),
            domain: default_smtp_domain(),
            max_message_bytes: default_max_message_bytes(),
            max_recipients: default_max_recipients(),
            max_connections: default_max_connections(),
            timeout_seconds: default_timeout_seconds(),
            credentials: Vec::new(),
            tls: None,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmtpCredential {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for SmtpCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmtpCredential")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmtpTlsConfig {
    pub certificate: PathBuf,
    pub private_key: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    #[serde(default = "default_http_address")]
    pub address: String,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            address: default_http_address(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// Directory storing `<id>.eml` and `<id>.json` files. Omitting it keeps messages in memory only.
    pub data_dir: Option<PathBuf>,
    #[serde(default = "default_max_messages")]
    pub max_messages: usize,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: None,
            max_messages: default_max_messages(),
        }
    }
}

impl Config {
    /// Checks only the file's permissions: call [`Config::validate`] once the command line overrides are applied.
    pub fn load(path: &Path) -> Result<Self> {
        let metadata = fs::metadata(path).with_context(|| format!("Failed to read '{}'", path.display()))?;
        let bytes = fs::read(path).with_context(|| format!("Failed to read '{}'", path.display()))?;
        let config: Config =
            serde_json::from_slice(&bytes).with_context(|| format!("Failed to parse '{}'", path.display()))?;
        if config.has_secrets() {
            let mode = metadata.permissions().mode();
            if mode & 0o007 != 0 {
                bail!(
                    "'{}' holds secrets and is readable by other users (mode {:o}): chmod o-rwx {}",
                    path.display(),
                    mode & 0o777,
                    path.display()
                );
            }
        }
        Ok(config)
    }

    pub fn has_secrets(&self) -> bool {
        self.login.is_some() || self.api_token.is_some() || !self.smtp.credentials.is_empty()
    }

    pub fn validate(&self) -> Result<()> {
        if self.smtp.max_message_bytes == 0 {
            bail!("smtp.max_message_bytes must be greater than 0");
        }
        if self.smtp.max_recipients == 0 {
            bail!("smtp.max_recipients must be greater than 0");
        }
        if self.smtp.max_connections == 0 {
            bail!("smtp.max_connections must be greater than 0");
        }
        if self.smtp.timeout_seconds == 0 {
            bail!("smtp.timeout_seconds must be greater than 0");
        }
        if self.storage.max_messages == 0 {
            bail!("storage.max_messages must be greater than 0");
        }
        if let Some(token) = &self.api_token
            && token.trim().is_empty()
        {
            bail!("api_token must not be empty");
        }
        if let Some(tls) = &self.smtp.tls {
            let mode = fs::metadata(&tls.private_key)
                .with_context(|| format!("Failed to read SMTP TLS key '{}'", tls.private_key.display()))?
                .permissions()
                .mode();
            if mode & 0o007 != 0 {
                bail!(
                    "SMTP TLS private key '{}' is readable by other users (mode {:o}): chmod o-rwx {}",
                    tls.private_key.display(),
                    mode & 0o777,
                    tls.private_key.display()
                );
            }
        }
        if let Some(login) = &self.login {
            login.validate().context("Invalid login configuration")?;
        }
        Ok(())
    }
}

fn default_smtp_address() -> String {
    "127.0.0.1:1025".to_string()
}

fn default_smtp_domain() -> String {
    "localhost".to_string()
}

fn default_max_message_bytes() -> usize {
    25 * 1024 * 1024
}

fn default_max_recipients() -> usize {
    100
}

fn default_max_connections() -> usize {
    64
}

fn default_timeout_seconds() -> u64 {
    30
}

fn default_http_address() -> String {
    "127.0.0.1:8025".to_string()
}

fn default_max_messages() -> usize {
    500
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn defaults_and_unknown_fields_rejection() {
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.smtp.address, "127.0.0.1:1025");
        assert_eq!(cfg.http.address, "127.0.0.1:8025");
        assert_eq!(cfg.storage.max_messages, 500);
        assert!(cfg.storage.data_dir.is_none());
        assert!(cfg.login.is_none());

        let err = serde_json::from_str::<Config>(r#"{"logn": {}}"#);
        assert!(err.is_err());
    }

    #[test]
    fn world_readable_config_with_secrets_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"api_token": "secret"}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        assert!(Config::load(&path).is_err());

        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(Config::load(&path).is_ok());
    }

    #[test]
    fn login_validation_delegates_to_oidc_login() {
        let remote_http = serde_json::from_str::<Config>(
            r#"{
                "login": {
                    "issuer": "http://idp.example.com",
                    "client_id": "id",
                    "client_secret": "sec",
                    "public_url": "https://mail.example.com",
                    "allow": "true"
                }
            }"#,
        )
        .unwrap();
        assert!(remote_http.validate().is_err());

        let bad_cel = serde_json::from_str::<Config>(
            r#"{
                "login": {
                    "issuer": "https://accounts.google.com",
                    "client_id": "id",
                    "client_secret": "sec",
                    "public_url": "https://mail.example.com",
                    "allow": "claims.hd =="
                }
            }"#,
        )
        .unwrap();
        assert!(bad_cel.validate().is_err());
    }
}
