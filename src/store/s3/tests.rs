use std::{
    collections::HashSet,
    pin::pin,
    task::{Context, Poll, Waker},
};

use super::{
    CHECKPOINT_EVERY, S3Store, segment_key,
    sim::{Hold, SimObjects, read_branches},
};
use crate::{
    btree::{Snapshot, WriteTxn, collect_garbage},
    store::{Error, MAIN_BRANCH, MemoryObjects, ObjectStore, PAGE_SIZE, PageId, PageStore, Root},
    test_util::{read_all, run},
};

fn put<O: ObjectStore>(
    store: &S3Store<O>,
    branch: &str,
    key: &[u8],
    value: &[u8],
) -> Result<Root, Error> {
    let mut txn = run(WriteTxn::begin(store, branch))?;
    run(txn.put(key, value))?;
    run(txn.commit())
}

fn get<O: ObjectStore>(store: &S3Store<O>, branch: &str, key: &[u8]) -> Option<Vec<u8>> {
    let snapshot = run(Snapshot::open(store, branch)).unwrap();
    run(read_all(&snapshot)).unwrap().remove(key)
}

#[test]
fn data_survives_reopening() {
    let objects = MemoryObjects::new();
    let large = vec![7; 100_000];
    {
        let store = run(S3Store::open(objects.clone())).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        put(&store, "dev", b"large", &large).unwrap();
    }
    let store = run(S3Store::open(objects)).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"1".to_vec()));
    assert_eq!(get(&store, MAIN_BRANCH, b"large"), None);
    assert_eq!(get(&store, "dev", b"large"), Some(large));
}

#[test]
fn pages_next_to_each_other_are_read_with_one_request() {
    let objects = MemoryObjects::new();
    let large = vec![9; 60 * PAGE_SIZE];
    put(
        &run(S3Store::open(objects.clone())).unwrap(),
        MAIN_BRANCH,
        b"large",
        &large,
    )
    .unwrap();
    let store = run(S3Store::open(objects.clone())).unwrap();
    let before = objects.requests().gets;
    assert_eq!(get(&store, MAIN_BRANCH, b"large"), Some(large));
    // Over 60 pages, which were written together.
    let gets = objects.requests().gets - before;
    assert!(gets <= 10, "{gets} requests");
}

#[test]
fn whoever_opens_last_has_the_database() {
    let objects = MemoryObjects::new();
    let first = run(S3Store::open(objects.clone())).unwrap();
    put(&first, MAIN_BRANCH, b"a", b"first").unwrap();
    let second = run(S3Store::open(objects)).unwrap();
    assert!(matches!(
        put(&first, MAIN_BRANCH, b"b", b"x"),
        Err(Error::TakenOver)
    ));
    assert!(matches!(
        run(first.create_branch("dev", MAIN_BRANCH)),
        Err(Error::TakenOver)
    ));
    // And for good: it does not try again.
    assert!(matches!(
        put(&first, MAIN_BRANCH, b"b", b"x"),
        Err(Error::TakenOver)
    ));
    put(&second, MAIN_BRANCH, b"b", b"second").unwrap();
    assert_eq!(get(&second, MAIN_BRANCH, b"a"), Some(b"first".to_vec()));
}

/// Whether or not a failed segment arrived, the next change saves it, and a commit that read
/// the content from before it conflicts.
#[test]
fn a_failed_change_is_saved_by_the_next_one() {
    for when in [Hold::BeforeArriving, Hold::AfterArriving] {
        let objects = SimObjects::default();
        let store = run(S3Store::open(objects.clone())).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
        objects.fail_next_put(when);
        let result = put(&store, MAIN_BRANCH, b"a", b"2");
        assert!(
            matches!(result, Err(Error::CommitUnknown)),
            "{when:?}: {result:?}"
        );
        // Not visible yet, as it is not known to be saved.
        assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"1".to_vec()));
        let result = put(&store, MAIN_BRANCH, b"b", b"3");
        assert!(
            matches!(result, Err(Error::Conflict { .. })),
            "{when:?}: {result:?}"
        );
        assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"2".to_vec()));
        put(&store, MAIN_BRANCH, b"b", b"3").unwrap();
    }
}

/// A client that disconnects drops the future of its commit while its segment is on the way.
#[test]
fn a_dropped_change_is_saved_by_the_next_one() {
    for hold in [Hold::BeforeArriving, Hold::AfterArriving] {
        let objects = SimObjects::default();
        let store = run(S3Store::open(objects.clone())).unwrap();
        objects.hold_next_put(hold);
        let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        run(txn.put(b"a", b"dropped")).unwrap();
        {
            let mut commit = pin!(txn.commit());
            let poll = commit
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            assert!(matches!(poll, Poll::Pending), "{hold:?}");
        }
        assert!(store.unsure_sequence().is_some());
        // Waiting for the turn must not wait for the dropped one.
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"dropped".to_vec()));
        assert_eq!(get(&store, "dev", b"a"), Some(b"dropped".to_vec()));
    }
}

#[test]
fn opening_starts_from_the_newest_checkpoint() {
    let objects = MemoryObjects::new();
    let store = run(S3Store::open(objects.clone())).unwrap();
    for i in 0..(CHECKPOINT_EVERY * 5 / 2) {
        put(&store, MAIN_BRANCH, &i.to_be_bytes(), b"value").unwrap();
    }
    drop(store);
    let checkpoints = run(objects.list("checkpoint/", None)).unwrap();
    assert_eq!(checkpoints.len(), 2, "{checkpoints:?}");
    let before = objects.requests();
    let store = run(S3Store::open(objects.clone())).unwrap();
    let gets = objects.requests().gets - before.gets;
    // One checkpoint, the headers after it, and one that is not there.
    assert!(gets <= CHECKPOINT_EVERY + 2, "{gets} requests");
    let value = get(&store, MAIN_BRANCH, &(CHECKPOINT_EVERY * 2).to_be_bytes());
    assert_eq!(value, Some(b"value".to_vec()));
    assert_eq!(
        read_branches(&store)[MAIN_BRANCH].len(),
        (CHECKPOINT_EVERY * 5 / 2) as usize
    );
}

#[test]
fn a_missing_segment_is_noticed() {
    let objects = MemoryObjects::new();
    let store = run(S3Store::open(objects.clone())).unwrap();
    for i in 0..5u8 {
        put(&store, MAIN_BRANCH, &[i], b"value").unwrap();
    }
    drop(store);
    run(objects.delete(&[segment_key(4)])).unwrap();
    let error = run(S3Store::open(objects)).err().unwrap();
    assert!(
        error.to_string().contains("a segment is missing"),
        "{error}"
    );
}

#[test]
fn a_segment_of_another_database_is_refused() {
    let (ours, theirs) = (MemoryObjects::new(), MemoryObjects::new());
    drop(run(S3Store::open(ours.clone())).unwrap());
    let other = run(S3Store::open(theirs.clone())).unwrap();
    put(&other, MAIN_BRANCH, b"a", b"1").unwrap();
    // Ours has segments 1 and 2, theirs one more.
    let key = segment_key(3);
    let bytes = run(theirs.get(&key)).unwrap().unwrap();
    run(ours.put_new(&key, bytes)).unwrap();
    let error = run(S3Store::open(ours)).err().unwrap();
    assert!(error.to_string().contains("another database"), "{error}");
}

#[test]
fn gc_forgets_dead_pages_and_never_hands_out_their_ids_again() {
    let objects = MemoryObjects::new();
    let store = run(S3Store::open(objects)).unwrap();
    for i in 0..20u8 {
        put(&store, MAIN_BRANCH, b"key", &[i; 3000]).unwrap();
    }
    let used = run(store.used_pages()).unwrap();
    let highest = store.state().pages.keys().max().copied().unwrap();
    let freed = run(collect_garbage(&store)).unwrap();
    assert!(freed > 0);
    assert_eq!(run(store.used_pages()).unwrap(), used - freed);
    assert_eq!(get(&store, MAIN_BRANCH, b"key"), Some(vec![19; 3000]));
    let ids: HashSet<PageId> = run(store.allocate(&[1, 1, 1]))
        .unwrap()
        .into_iter()
        .collect();
    assert!(ids.iter().all(|id| *id > highest), "{ids:?}");
}

#[test]
fn a_new_database_has_an_empty_main_branch() {
    let store = run(S3Store::open(MemoryObjects::new())).unwrap();
    let root = run(store.root(MAIN_BRANCH)).unwrap();
    assert_eq!(root.page, None);
    assert!(read_branches(&store)[MAIN_BRANCH].is_empty());
}
