pub mod capture;

#[cfg(feature = "source-screenshot")]
mod auto;

#[cfg(feature = "source-screenshot")]
pub use auto::{ScreenshotConfig, ScreenshotSource};
