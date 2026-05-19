// `fs` is always available — it has no extra deps and is the local-loop
// default. Other sinks pull non-trivial deps and stay feature-gated.
pub mod fs;

#[cfg(feature = "sink-s3")]
pub mod s3;

#[cfg(feature = "sink-backend")]
pub mod backend;
