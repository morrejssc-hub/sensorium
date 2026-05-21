pub mod probe;

#[cfg(feature = "source-active-window")]
mod auto;
#[cfg(feature = "source-active-window")]
mod exe_path;

#[cfg(feature = "source-active-window")]
pub use auto::{ActiveWindowConfig, ActiveWindowSource, render_for_vlm};

pub use probe::ActiveWindow;
