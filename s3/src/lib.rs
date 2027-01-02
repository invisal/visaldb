//! Objects in Amazon S3, or in another store that speaks its protocol, such as MinIO or R2.
//!
//! This crate only moves bytes. What they mean, and when a commit is safe, is decided in
//! `visaldb`, which tests it without S3.
//!
//! The AWS SDK needs tokio, but who uses a store may not run on it: the command line program
//! polls futures itself, and every client of the server has a runtime of its own. So all
//! requests run on a runtime that belongs to [`S3Objects`], and the caller only waits for the
//! answer, which works on any executor. This also means that a request whose future is dropped
//! still finishes.

use std::{future::Future, io, sync::Arc, time::Duration};

use aws_sdk_s3::{
    Client,
    config::{
        BehaviorVersion, Credentials, Region, RequestChecksumCalculation,
        ResponseChecksumValidation, timeout::TimeoutConfig,
    },
    error::{DisplayErrorContext, SdkError},
    types::{Delete, ObjectIdentifier},
};
use tokio::{
    runtime::{Handle, Runtime},
    sync::oneshot,
};
use visaldb::{
    Error, Result,
    store::{ObjectStore, Put},
};

/// Most keys that S3 deletes in one request.
const DELETE_BATCH: usize = 1000;

/// Longest that one attempt of a request may take, so that a lost connection does not make a
/// commit wait forever. A request that creates an object gets more time for a large one, see
/// [`attempt_timeout`].
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);

/// A line that is slow still carries this many bytes in a second, which is 2 Mbit.
const SLOWEST_LINE: u64 = 256 << 10;

/// How long one attempt to create an object of this many bytes may take. A flush after a time
/// without S3 can have up to `flush_limit`, 256 MB: with 60 s for any size, a line that is
/// slower than 35 Mbit a second could never send it, and no commit would work again.
fn attempt_timeout(length: usize) -> Duration {
    ATTEMPT_TIMEOUT + Duration::from_secs(length as u64 / SLOWEST_LINE)
}

/// Where the objects are.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub bucket: String,
    /// Put in front of every key, such as `visaldb/shop/`.
    pub prefix: String,
    /// Without one, it comes from where the AWS tools find it, such as `AWS_REGION`.
    pub region: Option<String>,
    /// For a store other than Amazon S3, such as `http://localhost:9000` for MinIO.
    pub endpoint: Option<String>,
    /// Without them, they are found the usual way of AWS.
    pub keys: Option<Keys>,
}

/// An access key, for a store that has no other way to log in, such as MinIO.
#[derive(Clone)]
pub struct Keys {
    pub access_key_id: String,
    pub secret_access_key: String,
}

/// Without the secret, so that a log does not have it.
impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let id = &self.access_key_id;
        f.write_fmt(format_args!("Keys {{ access_key_id: {id:?}, .. }}"))
    }
}

/// The objects under a prefix of a bucket.
///
/// Unless the options have keys, credentials are found the usual way of AWS: from the
/// environment, from `~/.aws`, or from the role of the machine.
pub struct S3Objects {
    client: Client,
    bucket: String,
    prefix: String,
    handle: Handle,
    /// Stops once nothing uses it.
    runtime: Arc<Stopping>,
}

/// Only `None` while it is dropped.
struct Stopping(Option<Runtime>);

impl S3Objects {
    pub async fn connect(options: Options) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("visaldb-s3")
            .enable_all()
            .build()?;
        let handle = runtime.handle().clone();
        let config = run(&handle, async move { Ok(load_config(&options).await) }).await;
        let config = config.map_err(io::Error::other)?;
        Ok(Self {
            client: Client::from_conf(config.0),
            bucket: config.1.bucket,
            prefix: config.1.prefix,
            handle,
            runtime: Arc::new(Stopping(Some(runtime))),
        })
    }

    /// The objects whose keys go on with `prefix`, such as `shop/`. They share the connections
    /// and the threads of this one.
    pub fn within(&self, prefix: &str) -> Self {
        Self {
            client: self.client.clone(),
            bucket: self.bucket.clone(),
            prefix: self.key(prefix),
            handle: self.handle.clone(),
            runtime: self.runtime.clone(),
        }
    }

    fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }
}

async fn load_config(options: &Options) -> (aws_sdk_s3::Config, Options) {
    let mut loader = aws_config::defaults(BehaviorVersion::latest()).timeout_config(
        TimeoutConfig::builder()
            .operation_attempt_timeout(ATTEMPT_TIMEOUT)
            .build(),
    );
    if let Some(region) = &options.region {
        loader = loader.region(Region::new(region.clone()));
    }
    if let Some(keys) = &options.keys {
        let (id, secret) = (keys.access_key_id.clone(), keys.secret_access_key.clone());
        loader = loader.credentials_provider(Credentials::new(id, secret, None, None, "config"));
    }
    let shared = loader.load().await;
    let mut config = aws_sdk_s3::config::Builder::from(&shared);
    if let Some(endpoint) = &options.endpoint {
        // Other stores take the bucket in the path, and may not know the checksums that the
        // SDK adds by default. Pages and headers have checksums of their own.
        config = config
            .endpoint_url(endpoint)
            .force_path_style(true)
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired);
        if shared.region().is_none() {
            // They need one for signing, but do not care which.
            config = config.region(Region::new("us-east-1"));
        }
    }
    (config.build(), options.clone())
}

impl Drop for Stopping {
    fn drop(&mut self) {
        // Dropping a runtime waits for its tasks, which is not allowed inside another runtime.
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// Runs the request on our runtime, and returns a future that waits for its answer on any
/// executor.
fn run<T, F>(handle: &Handle, request: F) -> impl Future<Output = Result<T>> + Send + use<T, F>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    let (sender, receiver) = oneshot::channel();
    handle.spawn(async move {
        let _ = sender.send(request.await);
    });
    async move {
        let stopped = || Error::Io(io::Error::other("the runtime for S3 has stopped"));
        receiver.await.unwrap_or_else(|_| Err(stopped()))
    }
}

/// The HTTP status of the answer, if there was one.
fn status<E, R: HasStatus>(error: &SdkError<E, R>) -> Option<u16> {
    error.raw_response().map(HasStatus::status)
}

trait HasStatus {
    fn status(&self) -> u16;
}

impl HasStatus for aws_sdk_s3::config::http::HttpResponse {
    fn status(&self) -> u16 {
        self.status().as_u16()
    }
}

fn failure(error: impl std::error::Error) -> Error {
    Error::Io(io::Error::other(DisplayErrorContext(error).to_string()))
}

impl S3Objects {
    /// The keys and sizes of the objects.
    fn list_objects(
        &self,
        prefix: &str,
        after: Option<&str>,
    ) -> impl Future<Output = Result<Vec<(String, u64)>>> + Send + use<> {
        let client = self.client.clone();
        let bucket = self.bucket.clone();
        let ours = self.prefix.clone();
        let prefix = self.key(prefix);
        let after = after.map(|after| self.key(after));
        run(&self.handle, async move {
            let mut objects = Vec::new();
            let mut token = None;
            loop {
                let request = client
                    .list_objects_v2()
                    .bucket(&bucket)
                    .prefix(&prefix)
                    .set_start_after(after.clone())
                    .set_continuation_token(token);
                let output = request.send().await.map_err(failure)?;
                for object in output.contents() {
                    let key = object.key().unwrap_or_default();
                    // Every key starts with our prefix, as it starts with `prefix`.
                    let key = key.strip_prefix(ours.as_str()).unwrap_or(key).to_owned();
                    let size = object.size().unwrap_or(0);
                    objects.push((key, u64::try_from(size).unwrap_or(0)));
                }
                token = output.next_continuation_token().map(str::to_owned);
                if token.is_none() {
                    return Ok(objects);
                }
            }
        })
    }
}

impl ObjectStore for S3Objects {
    fn put_new(&self, key: &str, bytes: Vec<u8>) -> impl Future<Output = Result<Put>> + Send {
        // Only this one: the others of the config stay, as timeouts are merged.
        let timeout = TimeoutConfig::builder()
            .operation_attempt_timeout(attempt_timeout(bytes.len()))
            .build();
        let request = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(self.key(key))
            .if_none_match("*")
            .body(bytes.into())
            .customize()
            .config_override(aws_sdk_s3::Config::builder().timeout_config(timeout));
        run(&self.handle, async move {
            match request.send().await {
                Ok(_) => Ok(Put::Created),
                Err(error) if status(&error) == Some(412) => Ok(Put::Exists),
                Err(error) => Err(failure(error)),
            }
        })
    }

    fn get_range(
        &self,
        key: &str,
        start: u64,
        length: u64,
    ) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send {
        let client = self.client.clone();
        let (bucket, key) = (self.bucket.clone(), self.key(key));
        run(&self.handle, async move {
            if length == 0 {
                // A range cannot be empty, so only ask whether it exists.
                let request = client.head_object().bucket(bucket).key(key);
                return match request.send().await {
                    Ok(_) => Ok(Some(Vec::new())),
                    Err(error) if status(&error) == Some(404) => Ok(None),
                    Err(error) => Err(failure(error)),
                };
            }
            let mut request = client.get_object().bucket(bucket).key(key);
            // Servers may not read an end that is larger than a signed number of 64 bits, and
            // answer as if the range started after the object. Without an end, it is the rest.
            let end = start
                .checked_add(length - 1)
                .filter(|end| *end <= i64::MAX as u64);
            match end {
                Some(end) => request = request.range(format!("bytes={start}-{end}")),
                None if start > 0 => request = request.range(format!("bytes={start}-")),
                None => {}
            }
            match request.send().await {
                Ok(output) => {
                    let bytes = output.body.collect().await.map_err(failure)?;
                    Ok(Some(bytes.to_vec()))
                }
                Err(error) if status(&error) == Some(404) => Ok(None),
                // The range starts at or after the end.
                Err(error) if status(&error) == Some(416) => Ok(Some(Vec::new())),
                Err(error) => Err(failure(error)),
            }
        })
    }

    fn list(
        &self,
        prefix: &str,
        after: Option<&str>,
    ) -> impl Future<Output = Result<Vec<String>>> + Send {
        let objects = self.list_objects(prefix, after);
        async move { Ok(objects.await?.into_iter().map(|(key, _)| key).collect()) }
    }

    fn list_sizes(&self, prefix: &str) -> impl Future<Output = Result<Vec<(String, u64)>>> + Send {
        self.list_objects(prefix, None)
    }

    fn delete(&self, keys: &[String]) -> impl Future<Output = Result<()>> + Send {
        let client = self.client.clone();
        let bucket = self.bucket.clone();
        let keys: Vec<_> = keys.iter().map(|key| self.key(key)).collect();
        run(&self.handle, async move {
            for batch in keys.chunks(DELETE_BATCH) {
                let objects = batch
                    .iter()
                    .map(|key| ObjectIdentifier::builder().key(key).build())
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(failure)?;
                let delete = Delete::builder()
                    .set_objects(Some(objects))
                    .quiet(true)
                    .build()
                    .map_err(failure)?;
                let request = client.delete_objects().bucket(&bucket).delete(delete);
                let output = request.send().await.map_err(failure)?;
                // The request can work while some of its keys fail. A missing key is no
                // failure in S3.
                if let Some(error) = output.errors().first() {
                    let message = format!(
                        "cannot delete {}: {} {}",
                        error.key().unwrap_or_default(),
                        error.code().unwrap_or_default(),
                        error.message().unwrap_or_default(),
                    );
                    return Err(Error::Io(io::Error::other(message)));
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_object_gets_more_time() {
        assert_eq!(attempt_timeout(0), Duration::from_secs(60));
        // An ordinary flush.
        assert_eq!(attempt_timeout(16 << 20), Duration::from_secs(60 + 64));
        // The most that waits.
        assert_eq!(attempt_timeout(256 << 20), Duration::from_secs(60 + 1024));
    }
}
