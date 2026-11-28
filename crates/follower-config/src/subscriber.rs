//! The `subscriber` section: settings for `zmq-xfer-sub`.

use crate::{check_pubkey, ConfigError, WireFormat};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubscriberConfig {
    /// Where to connect. Defaults to wherever the plugin binds, so the two
    /// cannot drift apart by accident.
    #[serde(default)]
    pub endpoint: Option<String>,

    /// Codec to decode with. Defaults to whatever the plugin encodes.
    #[serde(default)]
    pub wire_format: Option<WireFormat>,

    /// Mints to subscribe to, as `xfer/spl/<MINT>/` topic prefixes.
    #[serde(default)]
    pub mints: Vec<String>,

    /// Subscribe to `xfer/sol/`.
    #[serde(default)]
    pub sol: bool,

    /// Subscribe to `slot/` markers.
    #[serde(default)]
    pub slots: bool,

    /// Subscribe to everything, with an empty prefix. Required for gap
    /// detection to mean anything: with a topic filter the publisher's `seq`
    /// legitimately skips numbers.
    #[serde(default)]
    pub all: bool,

    /// Exit after this many messages. `null` runs until interrupted.
    #[serde(default)]
    pub limit: Option<u64>,

    /// Only report gaps and a final summary, no per-message output.
    #[serde(default)]
    pub quiet: bool,
}

impl SubscriberConfig {
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        for mint in &self.mints {
            check_pubkey("subscriber.mints entry", mint)?;
        }
        if self.endpoint.as_deref() == Some("") {
            return Err(ConfigError::Invalid(
                "subscriber.endpoint must not be empty; omit it to use plugin.endpoint".into(),
            ));
        }
        Ok(())
    }

    /// Topic prefixes to subscribe to.
    ///
    /// Nothing selected means everything, which is the useful default for a
    /// tool whose job is to look at the stream.
    pub fn topics(&self) -> Vec<String> {
        if self.all {
            return vec![String::new()];
        }
        let mut out = Vec::new();
        for mint in &self.mints {
            out.push(format!("xfer/spl/{mint}/"));
        }
        if self.sol {
            out.push("xfer/sol/".to_string());
        }
        if self.slots {
            out.push("slot/".to_string());
        }
        if out.is_empty() {
            out.push(String::new());
        }
        out
    }

    /// True when the subscription covers every topic, so a `seq` gap really
    /// means a lost message.
    pub fn tracks_seq(&self) -> bool {
        self.topics().iter().any(String::is_empty)
    }
}
