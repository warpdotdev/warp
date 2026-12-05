//! Dev-channel `warp-tui` binary (internal nightly builds).
//!
//! Mirrors `app/src/bin/dev.rs`: loads the internal `dev` channel config and
//! layers the dev feature flags, then hands off to the shared TUI entry point.

use anyhow::Result;
use warp_core::channel::{Channel, ChannelState};
use warp_features::{DEBUG_FLAGS, DOGFOOD_FLAGS, PREVIEW_FLAGS};

fn main() -> Result<()> {
    ChannelState::set(
        ChannelState::new(Channel::Dev, warp_channel_config::load_config!("dev"))
            .with_additional_features(DEBUG_FLAGS)
            .with_additional_features(DOGFOOD_FLAGS)
            .with_additional_features(PREVIEW_FLAGS),
    );

    warp_tui::run()
}
