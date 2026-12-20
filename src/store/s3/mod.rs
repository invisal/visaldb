//! A store in S3, or anything else with an [`ObjectStore`](super::ObjectStore). The design is
//! in `docs/s3.md`.

mod checkpoint;
mod encoding;
mod segment;
