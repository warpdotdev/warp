pub use terminal_model::TerminalModel;
pub use warp_terminal::model::grid::GridStorage;

#[cfg(test)]
#[macro_export]
macro_rules! assert_lines_approx_eq {
    ($actual:expr_2021, $expected:expr_2021) => {{
        float_cmp::assert_approx_eq!(
            warpui::units::Lines,
            $actual,
            warpui::units::IntoLines::into_lines($expected)
        )
    }};
}

pub mod alt_screen;
pub mod block;
pub mod blocks;
pub mod bootstrap;
pub mod header_grid;
pub mod rich_content;
pub mod secrets;

pub mod early_output;
pub(in crate::terminal) mod lifecycle;
pub mod session;
pub mod terminal_model;
#[cfg(any(test, feature = "test-util"))]
pub mod test_utils;

pub use lifecycle::{LifecycleRecoveryRecord, StartCommandOutcome};
