//! `RobineWake.Auth` as far as the device exposes it: whether an
//! administrator credential is provisioned (health) and its removal on a
//! factory reset. No route verifies a password in v1 (local access).

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

pub struct Auth {
    path: PathBuf,
}

impl Auth {
    /// `auth_path`: next to the settings file, as `/data/robine_wake_auth.json` in v1.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `load/1` or `credential_from_config/0` (`ROBINE_ADMIN_PASSWORD`).
    fn provisioned(&self) -> bool {
        let stored = std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|credential| credential.is_object());
        stored || std::env::var("ROBINE_ADMIN_PASSWORD").is_ok_and(|password| !password.is_empty())
    }

    /// `Auth.status/0`.
    pub fn status(&self) -> Value {
        let provisioned = self.provisioned();
        json!({
            "state": if provisioned { "available" } else { "degraded" },
            "provisioned": provisioned,
            "username": std::env::var("ROBINE_ADMIN_USERNAME").unwrap_or_else(|_| "admin".into()),
            "reason": if provisioned { Value::Null } else { json!("password_setup_required") },
        })
    }

    /// `Auth.factory_reset/0`.
    pub fn factory_reset(&self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}
