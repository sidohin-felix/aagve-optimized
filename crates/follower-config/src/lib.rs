//! One `config.json` for every tool in this repo.
//!
//! Nothing here takes command-line flags. The plugin, the subscriber, the MDBX
//! benchmark, the measurement scripts and the `agave-validator` invocation all
//! read their settings out of a single document, so there is one place to look
//! and one place to change.
//!
//! # Why `libpath` is at the top level
//!
//! Agave's Geyser plugin manager reads the file named by
//! `--geyser-plugin-config` and takes `libpath` from its top level to `dlopen`
//! the plugin. That is not negotiable, so `libpath` stays there and everything
//! else is nested in a named section.
//!
//! ```json
//! {
//!   "libpath": "/opt/solana/lib/libzmq_transfers.so",
//!   "plugin":     { "endpoint": "tcp://127.0.0.1:5556", "...": "..." },
//!   "subscriber": { "...": "..." },
//!   "validator":  { "...": "..." },
//!   "mdbx_bench": { "...": "..." },
//!   "churn":      { "...": "..." },
//!   "shadow":     { "...": "..." }
//! }
//! ```
//!
//! Every section rejects unknown fields, and so does the document itself, so a
//! mistyped setting *or* a mistyped section name is a startup error rather
//! than something silently ignored for the life of the process.
//!
//! # Defaults that chain
//!
//! A subscriber has to decode what the plugin encoded, and connect where the
//! plugin bound. Rather than repeat those and risk them drifting apart, the
//! subscriber's `endpoint` and `wire_format` default to the plugin's. See
//! [`SubscriberConfig::endpoint`] and [`Document::subscriber_wire_format`].

pub mod churn;
pub mod mdbx_bench;
pub mod plugin;
pub mod shadow;
pub mod subscriber;
pub mod validator;

pub use churn::ChurnConfig;
pub use mdbx_bench::MdbxBenchConfig;
pub use plugin::{PluginConfig, WireFormat};
pub use shadow::ShadowConfig;
pub use subscriber::SubscriberConfig;
pub use validator::ValidatorConfig;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The default config file, relative to the working directory.
pub const DEFAULT_PATH: &str = "config.json";

/// Environment variable naming the config file, for when the default will not
/// do and there are no flags to pass.
pub const PATH_ENV: &str = "FOLLOWER_CONFIG";

/// The whole config file.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    /// Path to the plugin's shared library. Read by Agave, not by the plugin.
    pub libpath: String,

    #[serde(default)]
    pub plugin: PluginConfig,

    #[serde(default)]
    pub subscriber: SubscriberConfig,

    #[serde(default)]
    pub validator: ValidatorConfig,

    #[serde(default)]
    pub mdbx_bench: MdbxBenchConfig,

    #[serde(default)]
    pub churn: ChurnConfig,

    #[serde(default)]
    pub shadow: ShadowConfig,

    /// Where this document was loaded from. Not part of the file; filled in by
    /// [`Document::load`] so a tool can refer back to it — the validator
    /// section needs it to pass `--geyser-plugin-config`.
    #[serde(skip)]
    pub source_path: PathBuf,
}

impl Document {
    /// Load, parse and validate the config file.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let mut doc: Document =
            serde_json::from_str(&text).map_err(|source| ConfigError::Parse {
                path: path.display().to_string(),
                source,
            })?;
        doc.source_path = path.to_path_buf();
        doc.validate()?;
        Ok(doc)
    }

    /// Load from `$FOLLOWER_CONFIG`, else from the path given, else from
    /// [`DEFAULT_PATH`].
    ///
    /// This is what a binary with no flags calls. The explicit path comes from
    /// a single positional argument, which is the one thing a tool cannot read
    /// out of its own config file.
    pub fn load_default(explicit: Option<&str>) -> Result<Self, ConfigError> {
        let from_env = std::env::var(PATH_ENV).ok();
        let path = explicit
            .map(str::to_string)
            .or(from_env)
            .unwrap_or_else(|| DEFAULT_PATH.to_string());
        Self::load(path)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.libpath.is_empty() {
            return Err(ConfigError::Invalid("libpath must not be empty".into()));
        }
        self.plugin.validate()?;
        self.subscriber.validate()?;
        self.validator.validate()?;
        self.mdbx_bench.validate()?;
        self.churn.validate()?;
        Ok(())
    }

    /// The endpoint a subscriber should connect to: its own if set, else
    /// wherever the plugin binds.
    pub fn subscriber_endpoint(&self) -> &str {
        self.subscriber
            .endpoint
            .as_deref()
            .unwrap_or(&self.plugin.endpoint)
    }

    /// The codec a subscriber should decode with: its own if set, else
    /// whatever the plugin encodes. Getting these out of step produces
    /// nothing but decode errors, so they default to agreeing.
    pub fn subscriber_wire_format(&self) -> WireFormat {
        self.subscriber
            .wire_format
            .unwrap_or(self.plugin.wire_format)
    }

    /// The `agave-validator` argument list this document describes.
    ///
    /// `--geyser-plugin-config` points back at this very file, so the path is
    /// never written down twice.
    pub fn validator_args(&self) -> Vec<String> {
        self.validator.to_args(&self.source_path)
    }
}

/// Check that a string is a base58-encoded 32-byte pubkey.
///
/// Worth doing at startup: a mistyped mint silently matches nothing, and the
/// symptom is an empty stream days later.
pub(crate) fn check_pubkey(what: &str, value: &str) -> Result<(), ConfigError> {
    match bs58::decode(value).into_vec() {
        Ok(bytes) if bytes.len() == 32 => Ok(()),
        _ => Err(ConfigError::Invalid(format!(
            "{what} {value:?} is not a base58 32-byte pubkey"
        ))),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("cannot parse config {path}: {source}")]
    Parse {
        path: String,
        source: serde_json::Error,
    },
    #[error("invalid config: {0}")]
    Invalid(String),
}
