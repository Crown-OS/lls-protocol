//! Authenticated encryption keyed per lane and direction, so lanes never coordinate.

mod lane_opener;
mod lane_sealer;
mod nonce;
mod replay_window;
mod session_secret;

pub use lane_opener::LaneOpener;
pub use lane_sealer::LaneSealer;
pub use replay_window::ReplayWindow;
pub use session_secret::{LaneKey, Role, SessionSecret, SessionTag};

#[cfg(test)]
mod tests;
