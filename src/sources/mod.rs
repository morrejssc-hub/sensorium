#[cfg(any(feature = "source-screenshot", feature = "source-quickcapture"))]
pub mod screenshot;

#[cfg(feature = "source-quickcapture")]
pub mod quickcapture;
