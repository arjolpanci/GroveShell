pub mod error;
pub mod explorer;
pub mod logging;
pub mod min_animate;
pub mod paths;
pub mod processes;
pub mod recovery;
pub mod taskbar_state;
pub mod touchpad_gestures;

#[cfg(windows)]
pub mod jobobject;

pub use error::{Error, Result};
