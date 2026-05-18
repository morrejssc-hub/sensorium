#[cfg(feature = "sink-fs")]
pub mod fs;

#[cfg(feature = "sink-s3")]
pub mod s3;

#[cfg(feature = "sink-backend")]
pub mod backend;
