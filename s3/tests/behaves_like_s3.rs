//! The same checks against `MemoryObjects` and against a real store, so that the one that tests
//! use cannot behave differently from S3 without us noticing.
//!
//! The real store is only used when `VISALDB_TEST_S3_BUCKET` is set. The bucket must exist,
//! and the credentials come the usual AWS way. For Amazon S3:
//!
//! ```sh
//! VISALDB_TEST_S3_BUCKET=my-bucket VISALDB_TEST_S3_REGION=ap-southeast-1 cargo test
//! ```
//!
//! For a server that speaks S3 on this computer, also give its address:
//!
//! ```sh
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... VISALDB_TEST_S3_BUCKET=visaldb-test \
//! VISALDB_TEST_S3_ENDPOINT=http://localhost:9000 cargo test
//! ```
//!
//! It must support `If-None-Match: *` on PUT, or the check that an object is created only
//! once fails. Each run uses a prefix of its own, and deletes what it created.

use std::{
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
    time::{SystemTime, UNIX_EPOCH},
};

use visaldb::store::{MemoryObjects, ObjectStore, Put};
use visaldb_s3::{Options, S3Objects};

/// More than one page of a listing, which has at most 1000 keys.
const MANY: usize = 1001;
/// How many threads create them.
const WRITERS: usize = 16;

#[test]
fn memory_behaves_like_s3() {
    block_on(check(&MemoryObjects::new()));
}

#[test]
fn s3_behaves_like_s3() {
    let Some(options) = options() else {
        eprintln!("skipped: VISALDB_TEST_S3_BUCKET is not set");
        return;
    };
    // Not on tokio, like the command line program.
    let objects = block_on(S3Objects::connect(options)).unwrap();
    block_on(check(&objects));
}

#[test]
fn s3_works_inside_another_runtime() {
    let Some(options) = options() else {
        eprintln!("skipped: VISALDB_TEST_S3_BUCKET is not set");
        return;
    };
    // Like a client of the server, which has a runtime of its own.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let objects = S3Objects::connect(options).await.unwrap();
        assert_eq!(objects.put_new("a", vec![1]).await.unwrap(), Put::Created);
        assert_eq!(objects.get("a").await.unwrap(), Some(vec![1]));
        objects.delete(&["a".to_owned()]).await.unwrap();
        // Dropped inside the runtime, which must not panic.
        drop(objects);
    });
}

/// A prefix of its own for each run, so that runs do not see each other's objects.
fn options() -> Option<Options> {
    let bucket = std::env::var("VISALDB_TEST_S3_BUCKET").ok()?;
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    Some(Options {
        bucket,
        prefix: format!("visaldb-test/{}-{}/", time.as_nanos(), std::process::id()),
        region: std::env::var("VISALDB_TEST_S3_REGION").ok(),
        endpoint: std::env::var("VISALDB_TEST_S3_ENDPOINT").ok(),
        keys: None,
    })
}

async fn check(objects: &impl ObjectStore) {
    // Nothing there yet.
    assert_eq!(objects.get("s/1").await.unwrap(), None);
    assert_eq!(objects.get_range("s/1", 0, 0).await.unwrap(), None);
    assert!(objects.list("", None).await.unwrap().is_empty());

    // Created once, and never changed.
    let bytes: Vec<u8> = (0..10).collect();
    assert_eq!(
        objects.put_new("s/1", bytes.clone()).await.unwrap(),
        Put::Created
    );
    assert_eq!(objects.put_new("s/1", vec![9]).await.unwrap(), Put::Exists);
    assert_eq!(objects.get("s/1").await.unwrap(), Some(bytes.clone()));

    // Ranges, also at and after the end.
    let range = async |start, length| objects.get_range("s/1", start, length).await.unwrap();
    assert_eq!(range(2, 3).await, Some(vec![2, 3, 4]));
    assert_eq!(range(8, 5).await, Some(vec![8, 9]));
    assert_eq!(range(0, u64::MAX).await, Some(bytes.clone()));
    assert_eq!(range(3, u64::MAX).await, Some(bytes[3..].to_vec()));
    assert_eq!(range(10, 1).await, Some(vec![]));
    assert_eq!(range(4, 0).await, Some(vec![]));
    assert_eq!(objects.get_range("s/9", 2, 3).await.unwrap(), None);

    // Listing: only the prefix, in order, and after a key.
    for key in ["s/3", "s/2", "t/1", "s0"] {
        assert_eq!(
            objects.put_new(key, Vec::new()).await.unwrap(),
            Put::Created
        );
    }
    assert_eq!(
        objects.list("s/", None).await.unwrap(),
        ["s/1", "s/2", "s/3"]
    );
    assert_eq!(
        objects.list("s/", Some("s/1")).await.unwrap(),
        ["s/2", "s/3"]
    );
    assert_eq!(
        objects.list("s/", Some("s/3")).await.unwrap(),
        [] as [&str; 0]
    );
    assert_eq!(objects.list("x/", None).await.unwrap(), [] as [&str; 0]);

    // More keys than one answer of S3 has, also for deleting.
    let many: Vec<_> = (0..MANY).map(|i| format!("m/{i:05}")).collect();
    // At the same time, as one after another takes minutes over the internet.
    thread::scope(|scope| {
        for keys in many.chunks(MANY.div_ceil(WRITERS)) {
            scope.spawn(move || {
                for key in keys {
                    let put = block_on(objects.put_new(key, vec![1])).unwrap();
                    assert_eq!(put, Put::Created);
                }
            });
        }
    });
    assert_eq!(objects.list("m/", None).await.unwrap(), many);
    let after = objects.list("m/", Some(&many[10])).await.unwrap();
    assert_eq!(after, many[11..]);

    // Deleting, also keys that do not exist.
    let mut all = objects.list("", None).await.unwrap();
    all.push("missing".to_owned());
    objects.delete(&all).await.unwrap();
    assert!(objects.list("", None).await.unwrap().is_empty());
    assert_eq!(objects.get("s/1").await.unwrap(), None);
    // A deleted key can be created again.
    assert_eq!(objects.put_new("s/1", vec![7]).await.unwrap(), Put::Created);
    objects.delete(&["s/1".to_owned()]).await.unwrap();
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs a future on this thread, without tokio.
fn block_on<T>(future: impl Future<Output = T>) -> T {
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(value) => return value,
            Poll::Pending => thread::park(),
        }
    }
}
