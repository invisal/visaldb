use std::{
    collections::HashSet,
    pin::{Pin, pin},
    task::{Context, Poll, Waker},
    time::Duration,
};

use super::{
    CHECKPOINT_EVERY, MIN_RETENTION, S3Options, S3Store,
    disk_cache::{DiskCache, PIECE, TemporaryDirectory},
    now, segment_key,
    sim::{Hold, SimObjects, read_branches},
    unchanged,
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

/// Writes two values of 30 pages in one segment, and then changes one of them, so that the
/// segment has less than half of its pages live. Returns its sequence.
fn sparse_segment<O: ObjectStore>(store: &S3Store<O>) -> u64 {
    let mut txn = run(WriteTxn::begin(store, MAIN_BRANCH)).unwrap();
    run(txn.put(b"x", &vec![1; 30 * PAGE_SIZE])).unwrap();
    run(txn.put(b"y", &vec![2; 30 * PAGE_SIZE])).unwrap();
    run(txn.commit()).unwrap();
    let sequence = store.sequence();
    put(store, MAIN_BRANCH, b"x", b"small").unwrap();
    sequence
}

/// Compaction that never chooses anything by itself.
fn without_compaction() -> S3Options {
    S3Options {
        compaction_bytes: 0,
        ..S3Options::default()
    }
}

fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn gc_compacts_a_sparse_segment() {
    let objects = MemoryObjects::new();
    let store = run(S3Store::open(objects.clone())).unwrap();
    let sparse = sparse_segment(&store);
    run(collect_garbage(&store)).unwrap();
    store.check();
    assert!(store.moved() >= 30, "{}", store.moved());
    assert!(store.state().segments[&sparse].info.died_at.is_some());
    // Nothing is read from it any more.
    run(objects.delete(&[segment_key(sparse)])).unwrap();
    assert_eq!(
        get(&store, MAIN_BRANCH, b"y"),
        Some(vec![2; 30 * PAGE_SIZE])
    );
    assert_eq!(get(&store, MAIN_BRANCH, b"x"), Some(b"small".to_vec()));
}

#[test]
fn small_segments_are_merged_once_they_are_enough() {
    let options = S3Options {
        small_segment_bytes: 8 * PAGE_SIZE,
        small_segment_age: Duration::ZERO,
        ..S3Options::default()
    };
    let store = run(S3Store::open_with(MemoryObjects::new(), options)).unwrap();
    // A branch each, so that every segment keeps a few live pages.
    for i in 0..12 {
        let branch = format!("b{i}");
        run(store.create_branch(&branch, MAIN_BRANCH)).unwrap();
        put(&store, &branch, b"key", &[i; 100]).unwrap();
    }
    let live = |store: &S3Store<MemoryObjects>| {
        let state = store.state();
        state
            .segments
            .values()
            .filter(|segment| segment.live > 0)
            .count()
    };
    assert!(live(&store) >= 12);
    run(collect_garbage(&store)).unwrap();
    store.check();
    // The new one, and the newest, which is left alone.
    assert!(live(&store) <= 2, "{} segments", live(&store));
    for i in 0..12 {
        assert_eq!(get(&store, &format!("b{i}"), b"key"), Some(vec![i; 100]));
    }
}

#[test]
fn young_small_segments_wait() {
    let store = run(S3Store::open(MemoryObjects::new())).unwrap();
    for i in 0..12 {
        let branch = format!("b{i}");
        run(store.create_branch(&branch, MAIN_BRANCH)).unwrap();
        put(&store, &branch, b"key", &[i; 100]).unwrap();
    }
    run(collect_garbage(&store)).unwrap();
    assert_eq!(store.moved(), 0);
}

/// GC can forget a page after compaction chose it, before it has the turn.
#[test]
fn compaction_does_not_bring_back_what_gc_forgot_before_it_had_the_turn() {
    let store = run(S3Store::open_with(
        MemoryObjects::new(),
        without_compaction(),
    ))
    .unwrap();
    sparse_segment(&store);
    run(collect_garbage(&store)).unwrap();
    let chosen = store.state().to_compact(now(), &S3Options::default());
    assert!(chosen.len() >= 30);
    let turn = run(store.turns.take());
    let mut moving = pin!(store.move_pages(chosen.clone()));
    assert!(poll_once(moving.as_mut()).is_pending());
    let (forgotten, _) = chosen[0];
    store.state_mut().forget(&[forgotten]);
    drop(turn);
    assert_eq!(run(moving).unwrap(), chosen.len() - 1);
    assert!(!store.state().pages.contains_key(&forgotten));
    store.check();
}

/// Or while its segment is on the way.
#[test]
fn compaction_does_not_bring_back_what_gc_forgot_while_it_was_sent() {
    let objects = SimObjects::default();
    let store = run(S3Store::open_with(objects.clone(), without_compaction())).unwrap();
    sparse_segment(&store);
    run(collect_garbage(&store)).unwrap();
    let chosen = store.state().to_compact(now(), &S3Options::default());
    objects.hold_next_put(Hold::BeforeArriving);
    let mut moving = pin!(store.move_pages(chosen.clone()));
    assert!(poll_once(moving.as_mut()).is_pending());
    let (forgotten, _) = chosen[0];
    store.state_mut().forget(&[forgotten]);
    run(moving).unwrap();
    assert!(!store.state().pages.contains_key(&forgotten));
    store.check();
}

#[test]
fn live_counts_are_rebuilt_from_a_checkpoint() {
    let objects = MemoryObjects::new();
    {
        let store = run(S3Store::open(objects.clone())).unwrap();
        sparse_segment(&store);
        for i in 0..CHECKPOINT_EVERY {
            put(&store, MAIN_BRANCH, &i.to_be_bytes(), b"value").unwrap();
        }
        run(collect_garbage(&store)).unwrap();
        for i in 0..CHECKPOINT_EVERY {
            put(&store, MAIN_BRANCH, &i.to_be_bytes(), b"again").unwrap();
        }
    }
    let store = run(S3Store::open(objects)).unwrap();
    store.check();
}

/// A writer knows that a segment is its own by its bytes. A segment of another writer must never
/// have the same, even when it changes the same, in the same millisecond.
#[test]
fn the_segment_of_another_writer_is_never_taken_for_ours() {
    for _ in 0..20 {
        let objects = SimObjects::default();
        let old = run(S3Store::open(objects.clone())).unwrap();
        objects.fail_next_put(Hold::BeforeArriving);
        let result = run(old.change(|state| Ok((unchanged(state), ()))));
        assert!(matches!(result, Err(Error::CommitUnknown)), "{result:?}");
        // Its claim is where the lost segment would have been, and changes nothing either.
        let new = run(S3Store::open(objects.clone())).unwrap();
        assert_eq!(new.sequence(), old.unsure_sequence().unwrap());
        assert!(matches!(
            put(&old, MAIN_BRANCH, b"a", b"old"),
            Err(Error::TakenOver)
        ));
        put(&new, MAIN_BRANCH, b"a", b"new").unwrap();
    }
}

/// Reclaim deletes at once.
fn no_retention() -> S3Options {
    S3Options {
        retention: Duration::ZERO,
        ..S3Options::default()
    }
}

fn exists(objects: &impl ObjectStore, key: &str) -> bool {
    run(objects.get_range(key, 0, 0)).unwrap().is_some()
}

#[test]
fn reclaim_deletes_dead_segments_and_opening_still_works() {
    let objects = MemoryObjects::new();
    let store = run(S3Store::open_with(objects.clone(), no_retention())).unwrap();
    let sparse = sparse_segment(&store);
    // GC compacts, and then reclaims.
    run(collect_garbage(&store)).unwrap();
    assert!(!exists(&objects, &segment_key(sparse)));
    // The claim of opening died at once.
    assert!(!exists(&objects, &segment_key(2)));
    store.check();
    drop(store);
    let store = run(S3Store::open_with(objects, no_retention())).unwrap();
    store.check();
    assert_eq!(
        get(&store, MAIN_BRANCH, b"y"),
        Some(vec![2; 30 * PAGE_SIZE])
    );
    assert_eq!(get(&store, MAIN_BRANCH, b"x"), Some(b"small".to_vec()));
}

#[test]
fn reclaim_keeps_what_died_within_the_retention() {
    let objects = MemoryObjects::new();
    let store = run(S3Store::open(objects.clone())).unwrap();
    let sparse = sparse_segment(&store);
    run(collect_garbage(&store)).unwrap();
    assert!(store.state().segments[&sparse].info.died_at.is_some());
    assert_eq!(run(store.reclaim()).unwrap(), 0);
    assert!(exists(&objects, &segment_key(sparse)));
}

/// Opening stops at the first missing segment after the newest checkpoint.
#[test]
fn reclaim_only_deletes_what_a_checkpoint_covers() {
    let store = run(S3Store::open_with(MemoryObjects::new(), no_retention())).unwrap();
    sparse_segment(&store);
    run(collect_garbage(&store)).unwrap();
    for i in 0..3u8 {
        run(store.create_branch(&format!("b{i}"), MAIN_BRANCH)).unwrap();
    }
    let state = store.state();
    assert!(
        state
            .segments
            .values()
            .any(|segment| segment.info.died_at > Some(state.checkpoint))
    );
    let (segments, _) = state.to_reclaim(u64::MAX);
    for sequence in segments {
        assert!(state.segments[&sequence].info.died_at <= Some(state.checkpoint));
    }
}

#[test]
fn only_the_checkpoints_that_a_restore_can_need_are_kept() {
    let options = |retention| S3Options {
        retention,
        checkpoint_every: 3,
        ..S3Options::default()
    };
    for (retention, kept) in [(Duration::ZERO, 1), (Duration::from_secs(3600), 7)] {
        let objects = MemoryObjects::new();
        let store = run(S3Store::open_with(objects.clone(), options(retention))).unwrap();
        for i in 0..20u8 {
            put(&store, MAIN_BRANCH, &[i], b"value").unwrap();
        }
        run(store.reclaim()).unwrap();
        let checkpoints = run(objects.list("checkpoint/", None)).unwrap();
        assert_eq!(checkpoints.len(), kept, "{retention:?}: {checkpoints:?}");
        drop(store);
        let store = run(S3Store::open_with(objects, options(retention))).unwrap();
        assert_eq!(get(&store, MAIN_BRANCH, &[19]), Some(b"value".to_vec()));
    }
}

/// A writer that was paused for longer than the retention finds the place of its next segment
/// free, as reclaim deleted the claim of the writer that replaced it.
#[test]
fn a_writer_back_from_a_long_pause_cannot_write_where_reclaim_deleted() {
    let objects = MemoryObjects::new();
    let old = run(S3Store::open_with(objects.clone(), no_retention())).unwrap();
    put(&old, MAIN_BRANCH, b"a", b"old").unwrap();
    let place = segment_key(old.sequence() + 1);
    let new = run(S3Store::open_with(objects.clone(), no_retention())).unwrap();
    put(&new, MAIN_BRANCH, b"b", b"new").unwrap();
    run(new.reclaim()).unwrap();
    assert!(!exists(&objects, &place));
    let result = put(&old, MAIN_BRANCH, b"c", b"lost");
    assert!(matches!(result, Err(Error::CommitUnknown)), "{result:?}");
    assert!(matches!(
        put(&old, MAIN_BRANCH, b"c", b"lost"),
        Err(Error::TakenOver)
    ));
    assert_eq!(
        run(old.reclaim()).err().map(|e| e.to_string()),
        Some(Error::TakenOver.to_string())
    );
    drop(new);
    let store = run(S3Store::open(objects)).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"b"), Some(b"new".to_vec()));
    assert_eq!(get(&store, MAIN_BRANCH, b"c"), None);
}

#[test]
fn a_replaced_writer_that_reads_a_deleted_segment_learns_it_was_replaced() {
    let objects = MemoryObjects::new();
    let old = run(S3Store::open_with(objects.clone(), no_retention())).unwrap();
    sparse_segment(&old);
    let new = run(S3Store::open_with(objects, no_retention())).unwrap();
    // Moves y, and deletes where the old writer still has it.
    run(collect_garbage(&new)).unwrap();
    let snapshot = run(Snapshot::open(&old, MAIN_BRANCH)).unwrap();
    let error = run(read_all(&snapshot)).err().unwrap();
    assert!(matches!(error, Error::TakenOver), "{error}");
}

#[test]
fn a_retention_shorter_than_five_minutes_is_refused() {
    let with = |retention| S3Options {
        retention,
        ..S3Options::default()
    };
    assert!(S3Options::default().check().is_ok());
    assert!(with(MIN_RETENTION).check().is_ok());
    let error = with(Duration::from_secs(299)).check().unwrap_err();
    assert!(error.to_string().contains("at least 5 minutes"), "{error}");
}

fn with_cache(cache: &DiskCache, retention: Duration) -> S3Options {
    S3Options {
        retention,
        disk_cache: Some(cache.clone()),
        ..S3Options::default()
    }
}

#[test]
fn what_a_commit_wrote_is_read_from_the_disk_cache() {
    let directory = TemporaryDirectory::new("store-cache");
    let cache = DiskCache::open(directory.path(), 64 * PIECE).unwrap();
    let objects = MemoryObjects::new();
    let options = with_cache(&cache, MIN_RETENTION);
    let large = vec![5; 40 * PAGE_SIZE];
    put(
        &run(S3Store::open_with(objects.clone(), options.clone())).unwrap(),
        MAIN_BRANCH,
        b"large",
        &large,
    )
    .unwrap();
    // Another store, so that no page is in memory.
    let store = run(S3Store::open_with(objects.clone(), options)).unwrap();
    let gets = objects.requests().gets;
    assert_eq!(get(&store, MAIN_BRANCH, b"large"), Some(large));
    assert_eq!(objects.requests().gets, gets);
}

#[test]
fn what_compaction_moved_is_not_written_to_the_disk_cache_and_what_reclaim_deleted_leaves_it() {
    let directory = TemporaryDirectory::new("store-cache-reclaim");
    let cache = DiskCache::open(directory.path(), 64 * PIECE).unwrap();
    let objects = MemoryObjects::new();
    let store = run(S3Store::open_with(
        objects,
        with_cache(&cache, Duration::ZERO),
    ))
    .unwrap();
    let sparse = sparse_segment(&store);
    let database = store.state().database;
    assert!(cache.file_of(database, sparse, 0).exists());
    run(collect_garbage(&store)).unwrap();
    assert!(store.moved() > 0);
    let compacted = store.sequence();
    assert!(!cache.file_of(database, compacted, 0).exists());
    assert!(!cache.file_of(database, sparse, 0).exists());
    assert_eq!(
        get(&store, MAIN_BRANCH, b"y"),
        Some(vec![2; 30 * PAGE_SIZE])
    );
}
