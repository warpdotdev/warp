//! Local-channel `warp-tui` binary (internal dev builds).
//!
//! Mirrors `app/src/bin/local.rs`: loads the internal `local` channel config
//! (via the `warp-channel-config` generator) and layers the dev feature flags,
//! then hands off to the shared TUI entry point. Run it through
//! `./script/run-tui`, which installs the generator first; running it directly
//! without `warp-channel-config` on PATH will panic with install instructions.

use anyhow::Result;
use warp_core::channel::{Channel, ChannelState};
use warp_features::{DEBUG_FLAGS, DOGFOOD_FLAGS, LOCAL_FLAGS, PREVIEW_FLAGS};

fn main() -> Result<()> {
    ChannelState::set(
        ChannelState::new(Channel::Local, warp_channel_config::load_config!("local"))
            .with_additional_features(DEBUG_FLAGS)
            .with_additional_features(DOGFOOD_FLAGS)
            .with_additional_features(PREVIEW_FLAGS)
            .with_additional_features(LOCAL_FLAGS),
    );

    warp_tui::run()
}
