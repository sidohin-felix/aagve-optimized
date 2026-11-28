//! The plugin's view of `config.json`.
//!
//! The document itself lives in [`follower_config`]; this module re-exports the
//! parts the plugin uses and maps the `plugin` section onto the extractor's
//! options. There are no command-line flags anywhere in this repo — Agave hands
//! the plugin a path through `--geyser-plugin-config`, and everything else
//! comes out of that one file.

pub use follower_config::{ConfigError, Document, PluginConfig, WireFormat};

use crate::extract::{ExtractOptions, MintFilter};

impl From<&PluginConfig> for ExtractOptions {
    fn from(cfg: &PluginConfig) -> Self {
        ExtractOptions {
            mints: if cfg.mints.is_empty() {
                MintFilter::All
            } else {
                MintFilter::Only(cfg.mints.clone())
            },
            publish_sol: cfg.publish_sol,
            publish_failed: cfg.publish_failed,
            decode_instructions: cfg.decode_instructions,
            collect_memos: cfg.collect_memos,
            skip_fee_only_sol: cfg.skip_fee_only_sol,
        }
    }
}
