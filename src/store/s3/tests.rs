use std::{
    collections::{BTreeMap, HashSet},
    future::poll_fn,
    pin::{Pin, pin},
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
    time::Duration,
};

use super::{
    CHECKPOINT_EVERY, CLOCK, Durability, LocalLog, MIN_RETENTION, Moment, S3Options, S3Store,
    checkpoint_of,
    disk::fake::{DiskFailure, FakeDisk},
    disk_cache::{DiskCache, PIECE},
    headers::AT_ONCE,
    segment_key,
    sim::{Failure, Hold, SimObjects, When, is_simulated, read_branches},
    unchanged,
};
use crate::{
    Database,
    btree::{Snapshot, WriteTxn, collect_garbage},
    relational::Value,
    store::{
        DirObjects, Error, MAIN_BRANCH, MemoryObjects, ObjectStore, PAGE_SIZE, PageId, PageStore,
        Put, Restore, RestoreTo, Root, Written,
    },
    test_util::{Random, TemporaryDirectory, block_on, for_long, read_all, run, with_seed},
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
fn real_time_does_not_pass_in_a_simulation() {
    CLOCK.set(Some(1_000));
    let moment = Moment::now();
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(moment.elapsed(), Duration::ZERO);
    CLOCK.set(Some(1_002));
    assert_eq!(moment.elapsed(), Duration::from_millis(2));
    CLOCK.set(None);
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

/// How many pages the page map has.
fn mapped<O: ObjectStore>(store: &S3Store<O>) -> usize {
    store.state().pages.len()
}

#[test]
fn what_a_commit_replaced_is_forgotten_without_a_gc() {
    let store = run(S3Store::open(MemoryObjects::new())).unwrap();
    for i in 0..20u8 {
        put(&store, MAIN_BRANCH, b"key", &[i]).unwrap();
    }
    // The last commit still had the root before it when its segment arrived.
    run(store.flush_if_due()).unwrap();
    store.check();
    assert_eq!(mapped(&store), 1);
    assert_eq!(run(collect_garbage(&store)).unwrap(), 0);
    assert_eq!(get(&store, MAIN_BRANCH, b"key"), Some(vec![19]));
}

#[test]
fn the_pages_of_a_large_value_that_a_commit_replaced_are_forgotten_without_a_gc() {
    let store = run(S3Store::open(MemoryObjects::new())).unwrap();
    put(&store, MAIN_BRANCH, b"other", &vec![9; 3 * PAGE_SIZE]).unwrap();
    for i in 0..5u8 {
        put(&store, MAIN_BRANCH, b"key", &vec![i; 10 * PAGE_SIZE]).unwrap();
    }
    run(store.flush_if_due()).unwrap();
    let with_large = mapped(&store);
    assert_eq!(run(collect_garbage(&store)).unwrap(), 0);
    // Also of one that is deleted, or replaced by a small one.
    put(&store, MAIN_BRANCH, b"key", b"small").unwrap();
    let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
    assert!(run(txn.delete(b"other")).unwrap());
    run(txn.commit()).unwrap();
    run(store.flush_if_due()).unwrap();
    store.check();
    assert_eq!(mapped(&store), 1, "of {with_large}");
    assert_eq!(run(collect_garbage(&store)).unwrap(), 0);
    assert_eq!(get(&store, MAIN_BRANCH, b"key"), Some(b"small".to_vec()));
    assert_eq!(get(&store, MAIN_BRANCH, b"other"), None);
}

#[test]
fn what_a_commit_replaced_stays_while_a_snapshot_from_before_reads() {
    let store = run(S3Store::open(MemoryObjects::new())).unwrap();
    put(&store, MAIN_BRANCH, b"key", b"old").unwrap();
    let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
    put(&store, MAIN_BRANCH, b"key", b"new").unwrap();
    put(&store, MAIN_BRANCH, b"key", b"newer").unwrap();
    run(store.flush_if_due()).unwrap();
    // Also the page of the second commit: the snapshot could have pinned its root.
    assert_eq!(mapped(&store), 3);
    assert_eq!(run(snapshot.get(b"key")).unwrap(), Some(b"old".to_vec()));
    drop(snapshot);
    run(store.flush_if_due()).unwrap();
    assert_eq!(mapped(&store), 1);
    assert_eq!(get(&store, MAIN_BRANCH, b"key"), Some(b"newer".to_vec()));
}

#[test]
fn what_a_commit_replaced_stays_if_another_branch_can_have_it() {
    let objects = MemoryObjects::new();
    let store = run(S3Store::open(objects.clone())).unwrap();
    put(&store, MAIN_BRANCH, b"key", b"shared").unwrap();
    run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
    put(&store, MAIN_BRANCH, b"key", b"main").unwrap();
    put(&store, MAIN_BRANCH, b"key", b"main again").unwrap();
    run(store.flush_if_due()).unwrap();
    // The page of the second commit was made after the branch, so only main had it.
    assert_eq!(mapped(&store), 2);
    assert_eq!(get(&store, "dev", b"key"), Some(b"shared".to_vec()));
    drop(store);
    // After opening, nothing says which pages two branches share.
    let store = run(S3Store::open(objects)).unwrap();
    put(&store, "dev", b"key", b"dev").unwrap();
    // Opening found the page again that was forgotten before. With the two of the branches
    // and the first of dev, these are four.
    assert_eq!(mapped(&store), 4);
    put(&store, "dev", b"key", b"dev again").unwrap();
    run(store.flush_if_due()).unwrap();
    // Only the page that was made since opening is forgotten: not the one that both branches
    // had, which dev replaced first.
    assert_eq!(mapped(&store), 4);
    // A GC still finds that one, and the one that opening found again.
    assert_eq!(run(collect_garbage(&store)).unwrap(), 2);
    assert_eq!(
        get(&store, MAIN_BRANCH, b"key"),
        Some(b"main again".to_vec())
    );
    assert_eq!(get(&store, "dev", b"key"), Some(b"dev again".to_vec()));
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
    let chosen = store.pages_to_compact(&S3Options::default());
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
    let chosen = store.pages_to_compact(&S3Options::default());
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

#[test]
fn a_replaced_writer_that_only_reads_learns_it_was_replaced() {
    let objects = MemoryObjects::new();
    let old = run(S3Store::open(objects.clone())).unwrap();
    run(old.check_newest(Duration::ZERO)).unwrap();
    assert!(!old.is_taken_over());
    let new = run(S3Store::open(objects.clone())).unwrap();
    // A request has just shown that it was the newest, so this asks nothing.
    let requests = objects.requests();
    run(old.check_newest(Duration::from_secs(60))).unwrap();
    assert_eq!(objects.requests(), requests);
    let result = run(old.check_newest(Duration::ZERO));
    assert!(matches!(result, Err(Error::TakenOver)), "{result:?}");
    assert!(old.is_taken_over());
    run(new.check_newest(Duration::ZERO)).unwrap();
}

#[test]
fn a_replaced_writer_that_only_reads_learns_it_after_its_place_was_deleted() {
    let objects = MemoryObjects::new();
    let old = run(S3Store::open_with(objects.clone(), no_retention())).unwrap();
    let place = segment_key(old.sequence() + 1);
    let new = run(S3Store::open_with(objects.clone(), no_retention())).unwrap();
    put(&new, MAIN_BRANCH, b"b", b"new").unwrap();
    run(new.reclaim()).unwrap();
    assert!(!exists(&objects, &place));
    let result = run(old.check_newest(Duration::ZERO));
    assert!(matches!(result, Err(Error::TakenOver)), "{result:?}");
}

#[test]
fn an_unsure_segment_does_not_look_like_another_writer() {
    let objects = SimObjects::default();
    let store = run(S3Store::open(objects.clone())).unwrap();
    objects.fail_next_put(Hold::AfterArriving);
    let result = put(&store, MAIN_BRANCH, b"a", b"1");
    assert!(matches!(result, Err(Error::CommitUnknown)), "{result:?}");
    run(store.check_newest(Duration::ZERO)).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"1".to_vec()));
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

/// Most checkpoints only have what changed since a full one, and are much smaller.
#[test]
fn a_checkpoint_only_has_what_changed_since_a_full_one() {
    let objects = MemoryObjects::new();
    let options = || S3Options {
        checkpoint_every: 5,
        ..without_compaction()
    };
    let store = run(S3Store::open_with(objects.clone(), options())).unwrap();
    let key = |i: u32| format!("key {i:05}").into_bytes();
    let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
    for i in 0..20_000 {
        run(txn.put(&key(i), &[7; 100])).unwrap();
    }
    run(txn.commit()).unwrap();
    for i in 0..23u32 {
        put(&store, MAIN_BRANCH, &key(i * 800), b"changed").unwrap();
        if i % 7 == 0 {
            run(collect_garbage(&store)).unwrap();
        }
    }
    store.check();
    let sizes = run(objects.list_sizes("checkpoint/")).unwrap();
    let (full, on_a_base): (Vec<_>, Vec<_>) = sizes.iter().partition(|(key, _)| !key.contains('-'));
    assert!(full.len() == 1 && on_a_base.len() >= 3, "{sizes:?}");
    let base = checkpoint_of(&full[0].0).unwrap().0;
    for (key, size) in &on_a_base {
        assert_eq!(checkpoint_of(key).unwrap().1, Some(base));
        assert!(size * 5 < full[0].1, "{sizes:?}");
    }
    let pages = store.state().pages.clone();
    let content = read_branches(&store);
    drop(store);

    // Opening reads the newest one and its base, and has the same page map, but for what was
    // forgotten since, which it finds again.
    let before = objects.requests();
    let store = run(S3Store::open_with(objects.clone(), options())).unwrap();
    assert!(objects.requests().gets - before.gets <= 2 + 5 + 1);
    store.check();
    assert!(read_branches(&store) == content);
    let opened = store.state().pages.clone();
    assert!(pages.iter().all(|(id, at)| opened.get(id) == Some(at)));
    assert!(opened.len() > pages.len());
    run(collect_garbage(&store)).unwrap();
    // What waited to be forgotten before is gone too.
    let left = store.state().pages.clone();
    assert!(left.iter().all(|(id, at)| pages.get(id) == Some(at)));
    assert!(read_branches(&store) == content);

    // With a full one that is gone, it says so, and does not open with half of the pages.
    drop(store);
    run(objects.delete(std::slice::from_ref(&full[0].0))).unwrap();
    let result = run(S3Store::open_with(objects, options()));
    assert!(matches!(result, Err(Error::CorruptObject(_))));
}

/// Where a page is now does not say whether the base has it: compaction can have moved it to a
/// segment after the base. Then its old place in the base was taken for where it is, and it
/// came back in a segment that reclaim had deleted.
#[test]
fn a_page_that_was_moved_and_then_forgotten_does_not_come_back_from_the_base() {
    let objects = MemoryObjects::new();
    let options = || S3Options {
        checkpoint_every: 1_000,
        retention: Duration::ZERO,
        ..without_compaction()
    };
    let store = run(S3Store::open_with(objects.clone(), options())).unwrap();
    // Much that stays, so that what changes is little next to it.
    let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
    for i in 0..5_000u32 {
        run(txn.put(format!("key {i:05}").as_bytes(), &[7; 100])).unwrap();
    }
    run(txn.commit()).unwrap();
    let sparse = sparse_segment(&store);
    run(collect_garbage(&store)).unwrap();
    // A full one, with the pages where they are before compaction.
    run(store.write_checkpoint()).unwrap();
    let old: Vec<_> = store.state().pages.keys().copied().collect();
    let chosen = store.pages_to_compact(&S3Options::default());
    assert!(run(store.move_pages(chosen)).unwrap() > 0);
    // The large value that was moved is deleted, so its pages are forgotten.
    let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
    assert!(run(txn.delete(b"y")).unwrap());
    run(txn.commit()).unwrap();
    run(collect_garbage(&store)).unwrap();
    let is_gone = |store: &S3Store<MemoryObjects>| {
        let state = store.state();
        old.iter()
            .filter(|id| !state.pages.contains_key(id))
            .count()
            >= 30
    };
    assert!(is_gone(&store));
    // Reclaim, which the GC runs, has written a checkpoint on top of the full one, and deleted
    // the segment that the pages were moved from.
    run(store.reclaim()).unwrap();
    assert!(!exists(&objects, &segment_key(sparse)));
    let checkpoints = run(objects.list("checkpoint/", None)).unwrap();
    assert!(checkpoints.last().unwrap().contains('-'), "{checkpoints:?}");
    drop(store);
    let store = run(S3Store::open_with(objects, options())).unwrap();
    assert!(is_gone(&store));
    store.check();
    put(&store, MAIN_BRANCH, b"new", b"value").unwrap();
    assert_eq!(run(store.compact()).unwrap(), 0);
    assert_eq!(get(&store, MAIN_BRANCH, b"new"), Some(b"value".to_vec()));
}

#[test]
fn only_the_checkpoints_that_a_restore_can_need_are_kept() {
    let options = |retention| S3Options {
        retention,
        checkpoint_every: 3,
        ..S3Options::default()
    };
    // Without a retention, the newest one and the full one that it is read on top of.
    for (retention, kept) in [(Duration::ZERO, 2), (Duration::from_secs(3600), 7)] {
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

fn local(directory: &TemporaryDirectory) -> S3Options {
    S3Options {
        durability: Durability::Local(LocalLog::new(directory.path())),
        ..S3Options::default()
    }
}

/// The bytes of all objects.
fn stored(objects: &MemoryObjects) -> u64 {
    let sizes = run(objects.list_sizes("")).unwrap();
    sizes.iter().map(|(_, size)| size).sum()
}

#[test]
fn the_status_has_the_size_of_all_objects_and_what_waits() {
    let directory = TemporaryDirectory::new("status");
    let objects = MemoryObjects::new();
    set_minute(0);
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    let created = store.status().oldest_restore;
    assert!(created.is_some());
    // Not known before the logs are listed.
    assert_eq!(store.status().stored_bytes, None);
    run(store.measure()).unwrap();
    // Enough segments for a checkpoint.
    for i in 0..CHECKPOINT_EVERY as u32 + 2 {
        put(&store, MAIN_BRANCH, &i.to_le_bytes(), &[1; 500]).unwrap();
        run(store.flush()).unwrap();
        assert_eq!(store.status().stored_bytes, Some(stored(&objects)));
    }
    assert!(!run(objects.list("checkpoint/", None)).unwrap().is_empty());
    let status = store.status();
    assert_eq!((status.waiting_bytes, status.waiting_for), (0, None));
    assert!(status.last_flush.is_some());
    set_minute(1);
    put(&store, MAIN_BRANCH, b"x", b"1").unwrap();
    set_minute(3);
    let status = store.status();
    assert!(status.waiting_bytes > 0);
    assert!(status.waiting_for >= Some(Duration::from_secs(120)));
    // Nothing is deleted yet, so it goes back to when the database was created.
    assert_eq!(status.oldest_restore, created);
    drop(store);

    // After a restart, and after reclaim deleted some of it.
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    run(store.measure()).unwrap();
    assert_eq!(store.status().stored_bytes, Some(stored(&objects)));
    set_minute(600);
    let before = stored(&objects);
    run(store.reclaim()).unwrap();
    assert!(stored(&objects) < before);
    assert_eq!(store.status().stored_bytes, Some(stored(&objects)));
    let retention = S3Options::default().retention.as_millis() as u64;
    let oldest = store.status().oldest_restore;
    assert_eq!(oldest, Some(super::now() - retention));
}

/// While S3 does not answer, the oldest change is the one that the failed flush took.
#[test]
fn what_a_failed_flush_took_still_waits() {
    let directory = TemporaryDirectory::new("status-failed");
    let objects = SimObjects::default();
    set_minute(0);
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
    objects.fail_puts_of("segment/", Hold::BeforeArriving, 1);
    run(store.flush()).unwrap_err();
    set_minute(5);
    put(&store, MAIN_BRANCH, b"b", b"2").unwrap();
    assert!(store.status().waiting_for >= Some(Duration::from_secs(300)));
    run(store.flush()).unwrap();
    assert_eq!(store.status().waiting_for, None);
}

/// The log files of the only database in `directory`, with their extensions.
fn log_files(directory: &TemporaryDirectory) -> Vec<String> {
    let mut files = Vec::new();
    for database in std::fs::read_dir(directory.path()).unwrap() {
        let database = database.unwrap();
        if !database.file_type().unwrap().is_dir() {
            continue;
        }
        for file in std::fs::read_dir(database.path()).unwrap() {
            let name = file.unwrap().file_name().to_string_lossy().into_owned();
            if name != "lock" {
                files.push(name);
            }
        }
    }
    files.sort();
    files
}

#[test]
fn with_a_local_log_a_commit_needs_no_request_and_a_flush_writes_one_segment() {
    let directory = TemporaryDirectory::new("log-flush");
    let objects = MemoryObjects::new();
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    let before = objects.requests();
    for i in 0..20u8 {
        put(&store, MAIN_BRANCH, &[i], &[i; 100]).unwrap();
    }
    run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
    assert_eq!(objects.requests(), before);
    assert_eq!(get(&store, "dev", &[7]), Some(vec![7; 100]));
    assert!(store.waiting() > 0);
    let sequence = store.sequence();
    assert!(run(store.flush()).unwrap());
    // The segment, and the log for restores.
    assert_eq!(objects.requests().puts, before.puts + 2);
    assert_eq!(store.sequence(), sequence + 1);
    assert_eq!(store.waiting(), 0);
    assert!(!run(store.flush()).unwrap());
    store.check();
    // Only the file that the next changes go to.
    assert_eq!(
        log_files(&directory).len(),
        1,
        "{:?}",
        log_files(&directory)
    );
    drop(store);
    // Another machine, without this log.
    let elsewhere = TemporaryDirectory::new("log-flush-elsewhere");
    let store = run(S3Store::open_with(objects, local(&elsewhere))).unwrap();
    assert_eq!(get(&store, "dev", &[19]), Some(vec![19; 100]));
}

#[test]
fn what_the_log_has_is_uploaded_after_a_crash() {
    let directory = TemporaryDirectory::new("log-crash");
    let objects = MemoryObjects::new();
    {
        let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
        put(&store, MAIN_BRANCH, b"flushed", b"1").unwrap();
        run(store.flush()).unwrap();
        put(&store, MAIN_BRANCH, b"logged", b"2").unwrap();
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        put(&store, "dev", b"large", &vec![3; 10 * PAGE_SIZE]).unwrap();
        // A crash: no flush.
    }
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    store.check();
    // Opening uploaded it.
    assert_eq!(store.waiting(), 0);
    drop(store);
    let elsewhere = TemporaryDirectory::new("log-crash-elsewhere");
    let store = run(S3Store::open_with(objects, local(&elsewhere))).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"flushed"), Some(b"1".to_vec()));
    assert_eq!(get(&store, MAIN_BRANCH, b"logged"), Some(b"2".to_vec()));
    assert_eq!(get(&store, "dev", b"large"), Some(vec![3; 10 * PAGE_SIZE]));
}

/// Every flush begins a new file of the log, so a database that changes rarely must not write
/// much of the zeros that go ahead of the records. A busy one writes more at once.
#[test]
fn a_new_log_file_starts_with_few_zeros() {
    let directory = TemporaryDirectory::new("log-zeros");
    let store = run(S3Store::open_with(MemoryObjects::new(), local(&directory))).unwrap();
    let size = || {
        let database = store.state().database;
        let hex: String = database
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let name = log_files(&directory).pop().unwrap();
        std::fs::metadata(directory.path().join(hex).join(name))
            .unwrap()
            .len()
    };
    put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
    assert!(size() <= 256 << 10, "{} bytes", size());
    // Random, as the log compresses pages.
    let mut random = Random::from_seed(1);
    for number in 0..700_u32 {
        let value: Vec<_> = (0..3000).map(|_| random.below(256) as u8).collect();
        put(&store, MAIN_BRANCH, &number.to_be_bytes(), &value).unwrap();
    }
    assert!(size() >= 2 << 20, "{} bytes", size());
    run(store.flush()).unwrap();
    put(&store, MAIN_BRANCH, b"b", b"2").unwrap();
    assert!(size() <= 256 << 10, "{} bytes after a flush", size());
}

#[test]
fn a_record_that_a_crash_cut_off_is_dropped() {
    let directory = TemporaryDirectory::new("log-torn");
    let objects = MemoryObjects::new();
    let path = {
        let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"saved").unwrap();
        put(&store, MAIN_BRANCH, b"b", b"torn").unwrap();
        let database = store.state().database;
        let hex: String = database
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let name = log_files(&directory).pop().unwrap();
        directory.path().join(hex).join(name)
    };
    // A few bytes of the end of the last record are missing. The zeros after the records are
    // still there.
    let mut bytes = std::fs::read(&path).unwrap();
    assert!(bytes.ends_with(&[0; 1000]));
    let end = bytes.iter().rposition(|byte| *byte != 0).unwrap() + 1;
    bytes[end - 5..end].fill(0);
    std::fs::write(&path, &bytes).unwrap();
    let store = run(S3Store::open_with(objects, local(&directory))).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"saved".to_vec()));
    assert_eq!(get(&store, MAIN_BRANCH, b"b"), None);
    put(&store, MAIN_BRANCH, b"c", b"after").unwrap();
    store.check();
}

/// The doc says: when the machine changes, what the old log has is lost, and if that disk
/// comes back, it must be thrown away.
#[test]
fn a_log_is_set_aside_if_another_machine_wrote_after_it() {
    let (here, there) = (
        TemporaryDirectory::new("log-here"),
        TemporaryDirectory::new("log-there"),
    );
    let objects = MemoryObjects::new();
    {
        let store = run(S3Store::open_with(objects.clone(), local(&here))).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"flushed").unwrap();
        run(store.flush()).unwrap();
        put(&store, MAIN_BRANCH, b"b", b"only in the log").unwrap();
    }
    // The other machine only opens it.
    drop(run(S3Store::open_with(objects.clone(), local(&there))).unwrap());
    let store = run(S3Store::open_with(objects, local(&here))).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"flushed".to_vec()));
    assert_eq!(get(&store, MAIN_BRANCH, b"b"), None);
    let files = log_files(&here);
    assert!(
        files.iter().any(|name| name.ends_with(".lost")),
        "{files:?}"
    );
    store.check();
}

#[test]
fn a_log_whose_changes_repeat_a_state_is_still_read_right() {
    let directory = TemporaryDirectory::new("log-repeat");
    let objects = MemoryObjects::new();
    {
        let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        run(store.delete_branch("dev")).unwrap();
        run(store.flush()).unwrap();
        // The same branches again, and then a change.
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        run(store.delete_branch("dev")).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
    }
    let store = run(S3Store::open_with(objects, local(&directory))).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"1".to_vec()));
    assert!(matches!(
        run(store.root("dev")),
        Err(Error::BranchNotFound(_))
    ));
}

/// If the disk is lost, the database is what the objects have. So GC must not forget what
/// it needs, although the log has newer branches.
#[test]
fn gc_keeps_what_the_objects_need_if_the_disk_is_lost() {
    let directory = TemporaryDirectory::new("log-gc");
    let objects = MemoryObjects::new();
    let mut options = local(&directory);
    options.retention = Duration::ZERO;
    {
        let store = run(S3Store::open_with(objects.clone(), options)).unwrap();
        let large = vec![1; 30 * PAGE_SIZE];
        put(&store, MAIN_BRANCH, b"large", &large).unwrap();
        run(store.flush()).unwrap();
        // Only in the log: replaces every page of what was flushed.
        put(&store, MAIN_BRANCH, b"large", b"small").unwrap();
        run(collect_garbage(&store)).unwrap();
        run(store.reclaim()).unwrap();
        store.check();
        // The checkpoint must have the pages of what was flushed.
        run(store.write_checkpoint()).unwrap();
        run(store.reclaim()).unwrap();
    }
    // The disk is lost.
    drop(directory);
    let elsewhere = TemporaryDirectory::new("log-gc-elsewhere");
    let store = run(S3Store::open_with(objects, local(&elsewhere))).unwrap();
    assert_eq!(
        get(&store, MAIN_BRANCH, b"large"),
        Some(vec![1; 30 * PAGE_SIZE])
    );
}

/// The same as the test before, without a GC: what a commit replaced is forgotten only when a
/// segment has the commit.
#[test]
fn what_a_commit_replaced_waits_for_the_flush_that_has_the_commit() {
    let directory = TemporaryDirectory::new("log-retired");
    let objects = MemoryObjects::new();
    let mut options = local(&directory);
    options.retention = Duration::ZERO;
    {
        let store = run(S3Store::open_with(objects.clone(), options)).unwrap();
        put(&store, MAIN_BRANCH, b"key", b"flushed").unwrap();
        run(store.flush()).unwrap();
        assert_eq!(mapped(&store), 1);
        let flushed = store.sequence();
        // Only in the log: replaces the page of what was flushed.
        put(&store, MAIN_BRANCH, b"key", b"logged").unwrap();
        assert!(!run(store.flush_if_due()).unwrap());
        assert_eq!(mapped(&store), 1);
        run(store.reclaim()).unwrap();
        run(store.write_checkpoint()).unwrap();
        run(store.reclaim()).unwrap();
        assert!(exists(&objects, &segment_key(flushed)));
    }
    // The disk is lost.
    drop(directory);
    let elsewhere = TemporaryDirectory::new("log-retired-elsewhere");
    let mut options = local(&elsewhere);
    options.retention = Duration::ZERO;
    let store = run(S3Store::open_with(objects, options)).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"key"), Some(b"flushed".to_vec()));
    put(&store, MAIN_BRANCH, b"key", b"logged").unwrap();
    run(store.flush()).unwrap();
    // The new page is in the map, and the old one is not.
    assert_eq!(mapped(&store), 1);
    store.check();
    assert_eq!(get(&store, MAIN_BRANCH, b"key"), Some(b"logged".to_vec()));
}

#[test]
fn a_flush_that_may_not_have_arrived_is_sent_again() {
    let directory = TemporaryDirectory::new("log-unsure");
    for when in [Hold::BeforeArriving, Hold::AfterArriving] {
        let objects = SimObjects::default();
        let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
        objects.fail_next_put(when);
        assert!(run(store.flush()).is_err());
        // Changes still work meanwhile.
        put(&store, MAIN_BRANCH, b"b", b"2").unwrap();
        assert!(run(store.flush_if_due()).unwrap());
        // The first sent the unsure one again, so this takes the second change.
        run(store.flush()).unwrap();
        assert_eq!(store.waiting(), 0);
        store.check();
        drop(store);
        let elsewhere = TemporaryDirectory::new("log-unsure-elsewhere");
        let store = run(S3Store::open_with(objects, local(&elsewhere))).unwrap();
        assert_eq!(
            get(&store, MAIN_BRANCH, b"a"),
            Some(b"1".to_vec()),
            "{when:?}"
        );
        assert_eq!(
            get(&store, MAIN_BRANCH, b"b"),
            Some(b"2".to_vec()),
            "{when:?}"
        );
    }
}

#[test]
fn a_flush_is_due_after_its_interval_or_its_size() {
    let directory = TemporaryDirectory::new("log-due");
    let mut log = LocalLog::new(directory.path());
    log.flush_interval = Duration::from_secs(3600);
    log.flush_size = 8 * PAGE_SIZE as u64;
    let options = S3Options {
        durability: Durability::Local(log.clone()),
        ..S3Options::default()
    };
    let objects = MemoryObjects::new();
    let store = run(S3Store::open_with(objects.clone(), options)).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"small").unwrap();
    assert!(!run(store.flush_if_due()).unwrap());
    put(&store, MAIN_BRANCH, b"b", &vec![0; 10 * PAGE_SIZE]).unwrap();
    assert!(run(store.flush_if_due()).unwrap());
    drop(store);
    log.flush_interval = Duration::ZERO;
    let options = S3Options {
        durability: Durability::Local(log),
        ..S3Options::default()
    };
    let store = run(S3Store::open_with(objects, options)).unwrap();
    assert!(!run(store.flush_if_due()).unwrap());
    put(&store, MAIN_BRANCH, b"c", b"small").unwrap();
    assert!(run(store.flush_if_due()).unwrap());

    // The interval can change while the store is open, and what waits then goes by the new one.
    store.set_flush_interval(Duration::from_secs(3600));
    put(&store, MAIN_BRANCH, b"d", b"small").unwrap();
    assert!(!run(store.flush_if_due()).unwrap());
    store.set_flush_interval(Duration::ZERO);
    assert!(run(store.flush_if_due()).unwrap());
    assert_eq!(get(&store, MAIN_BRANCH, b"d"), Some(b"small".to_vec()));
}

/// A log that is full once three large values wait, and that nothing flushes by itself.
fn small_limit(directory: &TemporaryDirectory) -> S3Options {
    let mut log = LocalLog::new(directory.path());
    log.flush_interval = Duration::from_secs(3600);
    log.flush_size = 8 * PAGE_SIZE as u64;
    log.flush_limit = 30 * PAGE_SIZE as u64;
    S3Options {
        durability: Durability::Local(log),
        ..S3Options::default()
    }
}

/// Puts large values until the log is full. Returns how many.
fn fill<O: ObjectStore>(store: &S3Store<O>) -> u8 {
    let limit = 30 * PAGE_SIZE as u64;
    let mut count = 0;
    while store.waiting() < limit {
        put(store, MAIN_BRANCH, &[count], &vec![count; 10 * PAGE_SIZE]).unwrap();
        count += 1;
    }
    count
}

#[test]
fn a_commit_flushes_first_when_the_log_is_full() {
    let directory = TemporaryDirectory::new("log-limit");
    let objects = SimObjects::default();
    let store = run(S3Store::open_with(objects.clone(), small_limit(&directory))).unwrap();
    let before = store.sequence();
    let count = fill(&store);
    // Nothing flushed it, as the commit that filled it found room.
    assert_eq!(store.sequence(), before);
    put(&store, MAIN_BRANCH, b"next", b"small").unwrap();
    assert_eq!(store.sequence(), before + 1);
    // Only the commit that waited is left.
    assert!(store.waiting() < 8 * PAGE_SIZE as u64);
    for key in 0..count {
        let value = vec![key; 10 * PAGE_SIZE];
        assert_eq!(get(&store, MAIN_BRANCH, &[key]), Some(value));
    }
    assert_eq!(get(&store, MAIN_BRANCH, b"next"), Some(b"small".to_vec()));
    store.check();
}

#[test]
fn a_full_log_takes_no_commit_while_the_storage_fails() {
    let directory = TemporaryDirectory::new("log-limit-fails");
    let objects = SimObjects::default();
    set_minute(0);
    let store = run(S3Store::open_with(objects.clone(), small_limit(&directory))).unwrap();
    objects.fail_puts_of("segment/", Hold::BeforeArriving, 3);
    // Below the limit, a storage that fails stops nothing.
    let count = fill(&store);
    let refused = |key: &[u8]| {
        let error = put(&store, MAIN_BRANCH, key, b"small").unwrap_err();
        let Error::FlushLimit { waiting, reason } = &error else {
            panic!("{error}");
        };
        // What waited before it asked. The flush that failed has set aside what it leaves out.
        assert!(*waiting >= store.waiting() && store.waiting() >= 30 * PAGE_SIZE as u64);
        assert!(reason.contains("simulated network failure"), "{reason}");
        assert!(error.to_string().contains("\"flush_limit\""), "{error}");
    };
    refused(b"first");
    // The next one does not ask again so soon.
    let requests = objects.requests().len();
    refused(b"second");
    assert_eq!(objects.requests().len(), requests);
    // Reads work, and nothing of the refused commits is there.
    assert_eq!(
        get(&store, MAIN_BRANCH, &[0]),
        Some(vec![0; 10 * PAGE_SIZE])
    );
    assert_eq!(get(&store, MAIN_BRANCH, b"first"), None);
    // Later it asks again, and that fails twice more.
    CLOCK.set(Some(at_minute(0) + 6_000));
    refused(b"third");
    assert!(objects.requests().len() > requests);
    CLOCK.set(Some(at_minute(0) + 12_000));
    refused(b"fourth");
    // Once the storage works, so do commits, without anyone else flushing.
    CLOCK.set(Some(at_minute(0) + 18_000));
    put(&store, MAIN_BRANCH, b"fifth", b"small").unwrap();
    assert!(store.waiting() < 8 * PAGE_SIZE as u64);
    store.check();
    drop(store);
    // Another machine has everything that was confirmed before the last commit.
    let elsewhere = TemporaryDirectory::new("log-limit-elsewhere");
    let store = run(S3Store::open_with(objects, small_limit(&elsewhere))).unwrap();
    for key in 0..count {
        let value = vec![key; 10 * PAGE_SIZE];
        assert_eq!(get(&store, MAIN_BRANCH, &[key]), Some(value));
    }
    assert_eq!(get(&store, MAIN_BRANCH, b"third"), None);
    CLOCK.set(None);
}

#[test]
fn a_commit_waits_for_the_flush_that_is_on_its_way_when_the_log_is_full() {
    let directory = TemporaryDirectory::new("log-limit-slow");
    let objects = SimObjects::default();
    let store = run(S3Store::open_with(objects.clone(), small_limit(&directory))).unwrap();
    fill(&store);
    objects.hold_next_put(Hold::BeforeArriving);
    let mut flushing = pin!(store.flush());
    assert!(poll_once(flushing.as_mut()).is_pending());
    let mut committing = pin!(async {
        let mut txn = WriteTxn::begin(&store, MAIN_BRANCH).await?;
        txn.put(b"next", b"small").await?;
        txn.commit().await
    });
    // It is slow, but nothing has failed.
    assert!(poll_once(committing.as_mut()).is_pending());
    assert!(run(flushing).unwrap());
    let sequence = store.sequence();
    run(committing).unwrap();
    // That flush made room, so the commit did not flush again.
    assert_eq!(store.sequence(), sequence);
    assert_eq!(get(&store, MAIN_BRANCH, b"next"), Some(b"small".to_vec()));
    store.check();
}

fn log_of(options: &mut S3Options) -> &mut LocalLog {
    match &mut options.durability {
        Durability::Local(log) => log,
        Durability::S3 => panic!("no local log"),
    }
}

#[test]
fn the_flush_limit_cannot_be_below_the_flush_size() {
    let directory = TemporaryDirectory::new("log-limit-setting");
    let mut options = small_limit(&directory);
    options.check().unwrap();
    log_of(&mut options).flush_limit = 8 * PAGE_SIZE as u64 - 1;
    // Opening only checks outside of tests.
    let error = options.check().unwrap_err();
    assert!(matches!(error, Error::InvalidSetting(_)), "{error}");
}

#[test]
fn two_stores_cannot_share_a_log() {
    let directory = TemporaryDirectory::new("log-lock");
    let objects = MemoryObjects::new();
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    let error = run(S3Store::open_with(objects.clone(), local(&directory)))
        .err()
        .unwrap();
    assert!(error.to_string().contains("another process"), "{error}");
    drop(store);
    run(S3Store::open_with(objects, local(&directory))).unwrap();
}

/// After a failed write, the log may have the change or not.
#[test]
fn a_failed_write_to_the_log_is_unknown_and_stops_changes() {
    let directory = TemporaryDirectory::new("log-fail");
    let objects = MemoryObjects::new();
    {
        let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
        store.fail_next_log_write();
        assert!(matches!(
            put(&store, MAIN_BRANCH, b"b", b"2"),
            Err(Error::CommitUnknown)
        ));
        assert_eq!(get(&store, MAIN_BRANCH, b"b"), None);
        assert!(matches!(
            put(&store, MAIN_BRANCH, b"c", b"3"),
            Err(Error::Io(_))
        ));
        // What is in the log can still be flushed.
        run(store.flush()).unwrap();
    }
    let store = run(S3Store::open_with(objects, local(&directory))).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"1".to_vec()));
    // Half a record is cut off.
    assert_eq!(get(&store, MAIN_BRANCH, b"b"), None);
    put(&store, MAIN_BRANCH, b"c", b"3").unwrap();
}

/// Writes a commit after the newest one, without the sync that makes it count.
fn write<O: ObjectStore>(store: &S3Store<O>, key: &[u8]) -> (Root, Written) {
    let mut txn = run(WriteTxn::begin_at_newest(store, MAIN_BRANCH)).unwrap();
    run(txn.put(key, b"")).unwrap();
    run(txn.commit_unsynced()).unwrap()
}

fn has<O: ObjectStore>(store: &S3Store<O>, key: &[u8]) -> bool {
    get(store, MAIN_BRANCH, key).is_some()
}

#[test]
fn a_commit_that_is_written_counts_after_a_sync() {
    let directory = TemporaryDirectory::new("log-written");
    let objects = MemoryObjects::new();
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"").unwrap();
    let old = *run(store.root(MAIN_BRANCH)).unwrap();

    // The second one is written after the first, which is not synced.
    let (first_root, first) = write(&store, b"b");
    let (second_root, second) = write(&store, b"c");
    assert_eq!(second_root.version.0, old.version.0 + 2);
    assert_eq!(*run(store.newest_root(MAIN_BRANCH)).unwrap(), second_root);
    // Nobody else has them, and a commit after the old root is too late.
    assert_eq!(*run(store.root(MAIN_BRANCH)).unwrap(), old);
    assert!(!has(&store, b"b") && !has(&store, b"c"));
    assert!(matches!(
        put(&store, MAIN_BRANCH, b"d", b""),
        Err(Error::Conflict { .. })
    ));

    // One sync is for both.
    run(store.sync_commit(second)).unwrap();
    assert_eq!(*run(store.root(MAIN_BRANCH)).unwrap(), second_root);
    assert!(has(&store, b"b") && has(&store, b"c"));
    run(store.sync_commit(first)).unwrap();
    assert_ne!(first_root, second_root);
    store.check();

    // A flush does not leave out what is only written.
    let (_, third) = write(&store, b"e");
    assert!(run(store.flush()).unwrap());
    assert!(has(&store, b"e"));
    run(store.sync_commit(third)).unwrap();
    // Neither does another change, which only knows what counts.
    let (_, fourth) = write(&store, b"f");
    run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
    assert!(get(&store, "dev", b"f").is_some());
    run(store.sync_commit(fourth)).unwrap();
    drop(store);

    let store = run(S3Store::open_with(objects, local(&directory))).unwrap();
    for key in [b"a", b"b", b"c", b"e", b"f"] {
        assert!(has(&store, key), "{key:?}");
    }
    assert!(!has(&store, b"d"));
}

fn on_fake_disk(directory: &TemporaryDirectory, fake: &FakeDisk) -> S3Options {
    let mut log = LocalLog::new(directory.path().join("log"));
    log.fake_disk = Some(fake.clone());
    S3Options {
        durability: Durability::Local(log),
        ..S3Options::default()
    }
}

/// All commits that waited for a sync that failed are unknown, and none of them counts.
#[test]
fn a_failed_sync_loses_all_that_were_written_and_stops_changes() {
    let directory = TemporaryDirectory::new("log-sync-fails");
    let fake = FakeDisk::new(directory.path());
    let objects = MemoryObjects::new();
    {
        let store = run(S3Store::open_with(
            objects.clone(),
            on_fake_disk(&directory, &fake),
        ));
        let store = store.unwrap();
        put(&store, MAIN_BRANCH, b"a", b"").unwrap();
        let (_, first) = write(&store, b"b");
        let (_, second) = write(&store, b"c");
        fake.plan(fake.operations().len(), DiskFailure::Error);
        assert!(matches!(
            run(store.sync_commit(first)),
            Err(Error::CommitUnknown)
        ));
        assert!(fake.has_failed());
        // Also the one that did not sync itself.
        assert!(matches!(
            run(store.sync_commit(second)),
            Err(Error::CommitUnknown)
        ));
        assert!(!has(&store, b"b") && !has(&store, b"c"));
        assert!(matches!(
            put(&store, MAIN_BRANCH, b"d", b""),
            Err(Error::Io(_))
        ));
        // What counted before can still be flushed, and the next file begins without the two.
        run(store.flush()).unwrap();
        store.check();
    }
    fake.restart();
    let store = run(S3Store::open_with(objects, on_fake_disk(&directory, &fake))).unwrap();
    assert!(has(&store, b"a"));
    assert!(!has(&store, b"b") && !has(&store, b"c"));
    put(&store, MAIN_BRANCH, b"d", b"").unwrap();
}

/// A commit that could not be written also ends those that were written before it and wait
/// for their sync: the log is not synced any more after that.
#[test]
fn a_failed_write_loses_what_waited_for_a_sync() {
    let directory = TemporaryDirectory::new("log-write-fails");
    let objects = MemoryObjects::new();
    let store = run(S3Store::open_with(objects, local(&directory))).unwrap();
    let (_, first) = write(&store, b"a");
    store.fail_next_log_write();
    let mut txn = run(WriteTxn::begin_at_newest(&store, MAIN_BRANCH)).unwrap();
    run(txn.put(b"b", b"")).unwrap();
    assert!(matches!(
        run(txn.commit_unsynced()),
        Err(Error::CommitUnknown)
    ));
    assert!(matches!(
        run(store.sync_commit(first)),
        Err(Error::CommitUnknown)
    ));
    assert!(!has(&store, b"a") && !has(&store, b"b"));
    run(store.flush()).unwrap();
    store.check();
}

/// The power fails after two commits were written, and before their sync. Any number of the
/// first ones can be there, and never the second without the first.
#[test]
fn a_power_failure_before_the_sync_never_keeps_a_commit_without_the_one_before() {
    let mut found = [0; 3];
    for seed in 0..200 {
        with_seed(seed, || {
            let mut random = Random::from_seed(seed);
            let directory = TemporaryDirectory::new("log-power");
            let fake = FakeDisk::new(directory.path());
            let objects = MemoryObjects::new();
            let open = || {
                run(S3Store::open_with(
                    objects.clone(),
                    on_fake_disk(&directory, &fake),
                ))
            };
            let store = open().unwrap();
            put(&store, MAIN_BRANCH, b"a", &vec![1; random.below(20_000)]).unwrap();
            let mut txn = run(WriteTxn::begin_at_newest(&store, MAIN_BRANCH)).unwrap();
            run(txn.put(b"b", &vec![2; random.below(20_000)])).unwrap();
            run(txn.commit_unsynced()).unwrap();
            let mut txn = run(WriteTxn::begin_at_newest(&store, MAIN_BRANCH)).unwrap();
            run(txn.put(b"c", &vec![3; random.below(20_000)])).unwrap();
            run(txn.commit_unsynced()).unwrap();
            drop(store);
            fake.lose_power(&mut random);

            let store = open().unwrap();
            assert!(has(&store, b"a"));
            let kept = [has(&store, b"b"), has(&store, b"c")];
            assert!(kept != [false, true], "the second without the first");
            found[kept.iter().filter(|kept| **kept).count()] += 1;
            // And it stays like that.
            put(&store, MAIN_BRANCH, b"d", b"").unwrap();
            drop(store);
            fake.lose_power(&mut random);
            let store = open().unwrap();
            assert_eq!([has(&store, b"b"), has(&store, b"c")], kept);
            assert!(has(&store, b"d"));
        });
    }
    assert!(found.iter().all(|count| *count > 10), "{found:?}");
}

const MINUTE: u64 = 60_000;

/// Sets the clock of this thread to some minutes after a time.
fn set_minute(minute: u64) {
    CLOCK.set(Some(at_minute(minute)));
}

fn at_minute(minute: u64) -> u64 {
    // 2027-01-15 08:00
    1_800_000_000_000 + minute * MINUTE
}

fn to_new<'a>(name: &'a str, minute: u64) -> Restore<'a> {
    Restore {
        from: MAIN_BRANCH,
        time: at_minute(minute),
        to: RestoreTo::New(name),
    }
}

/// A database with a retention of an hour, in which `a` was 1 at minute 0, and is 2 since
/// minute 10. Nothing of the first state is in the page map any more.
fn changed_at_ten<O: ObjectStore>(objects: O, options: S3Options) -> S3Store<O> {
    set_minute(0);
    let store = run(S3Store::open_with(objects, options)).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
    run(store.flush()).unwrap();
    set_minute(10);
    put(&store, MAIN_BRANCH, b"a", b"2").unwrap();
    run(store.flush()).unwrap();
    set_minute(20);
    // With a local log, the flush has forgotten the page of the first state already.
    run(collect_garbage(&store)).unwrap();
    assert_eq!(store.state().pages.len(), 1);
    store
}

#[test]
fn a_restore_brings_back_what_gc_forgot_and_it_stays_after_opening() {
    // Opening from the first segment, and from a checkpoint after the restore.
    for checkpoint_every in [CHECKPOINT_EVERY, 1] {
        let objects = MemoryObjects::new();
        let options = || S3Options {
            checkpoint_every,
            ..S3Options::default()
        };
        let store = changed_at_ten(objects.clone(), options());
        let changed = run(store.restore(to_new("fix", 5))).unwrap();
        assert_eq!(changed, at_minute(0));
        store.check();
        for store in [store, run(S3Store::open_with(objects, options())).unwrap()] {
            assert_eq!(get(&store, "fix", b"a"), Some(b"1".to_vec()));
            assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"2".to_vec()));
            // It is a branch like any other, also for GC and for changes.
            assert_eq!(run(collect_garbage(&store)).unwrap(), 0);
            store.check();
            assert_eq!(get(&store, "fix", b"a"), Some(b"1".to_vec()));
        }
    }
}

/// A database on a local disk is kept like one in S3, so it can go back in time too, and what
/// reclaim deletes leaves the disk.
#[test]
fn a_database_in_a_directory_goes_back_in_time() {
    let directory = TemporaryDirectory::new("store-dir");
    let objects = DirObjects::open(directory.path()).unwrap();
    drop(changed_at_ten(objects.clone(), S3Options::default()));
    let store = run(S3Store::open(objects.clone())).unwrap();
    assert_eq!(run(store.restore(to_new("fix", 5))).unwrap(), at_minute(0));
    assert_eq!(get(&store, "fix", b"a"), Some(b"1".to_vec()));
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"2".to_vec()));

    let files = || {
        std::fs::read_dir(directory.path().join("segment"))
            .unwrap()
            .count()
    };
    run(store.delete_branch("fix")).unwrap();
    run(collect_garbage(&store)).unwrap();
    let before = files();
    set_minute(24 * 60);
    run(store.reclaim()).unwrap();
    assert!(files() < before, "{} of {before} files", files());
    drop(store);
    let store = run(S3Store::open(objects)).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"2".to_vec()));
}

#[test]
fn a_restore_of_the_same_branch_can_keep_what_it_was_and_be_undone() {
    let store = changed_at_ten(MemoryObjects::new(), S3Options::default());
    let same = |minute, keeping| Restore {
        from: MAIN_BRANCH,
        time: at_minute(minute),
        to: RestoreTo::Same { keeping },
    };
    let version = run(store.root(MAIN_BRANCH)).unwrap().version;
    run(store.restore(same(5, Some("before")))).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"1".to_vec()));
    assert_eq!(get(&store, "before", b"a"), Some(b"2".to_vec()));
    assert!(run(store.root(MAIN_BRANCH)).unwrap().version > version);
    // Even without the branch, the time before the restore is still there.
    run(store.delete_branch("before")).unwrap();
    run(collect_garbage(&store)).unwrap();
    set_minute(30);
    run(store.restore(same(15, None))).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"2".to_vec()));
}

#[test]
fn open_transactions_cannot_commit_over_a_restore() {
    let database = Database::new(changed_at_ten(MemoryObjects::new(), S3Options::default()));
    // It touches nothing that the restore changes, but we do not know what that is.
    let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
    run(txn.put(b"b", b"3")).unwrap();
    let to = RestoreTo::Same { keeping: None };
    run(database.restore(Restore {
        to,
        ..to_new("", 5)
    }))
    .unwrap();
    let mut later = run(database.write(MAIN_BRANCH)).unwrap();
    run(later.put(b"c", b"4")).unwrap();
    run(later.commit()).unwrap();
    let result = run(txn.commit());
    assert!(matches!(result, Err(Error::Conflict { .. })), "{result:?}");
    assert_eq!(
        get(database.store(), MAIN_BRANCH, b"a"),
        Some(b"1".to_vec())
    );
}

#[test]
fn a_restore_that_cannot_work_says_why_and_changes_nothing() {
    let store = changed_at_ten(MemoryObjects::new(), S3Options::default());
    set_minute(90);
    let missing = Restore {
        from: "missing",
        ..to_new("fix", 80)
    };
    for (restore, reason) in [
        (to_new("fix", 91), "in the future"),
        (
            to_new("fix", 29),
            "the retention of this database, which is 60 minutes",
        ),
        (to_new(MAIN_BRANCH, 80), "exists"),
        (missing, "missing"),
    ] {
        let error = run(store.restore(restore)).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
    }
    assert_eq!(run(store.branches()).unwrap(), [MAIN_BRANCH]);

    set_minute(100);
    let young = run(S3Store::open(MemoryObjects::new())).unwrap();
    let error = run(young.restore(to_new("fix", 99))).unwrap_err();
    assert!(error.to_string().contains("did not exist"), "{error}");
}

/// A segment without pages is dead at once, but it can be the only one that knows what the
/// branches were.
#[test]
fn reclaim_keeps_the_state_of_the_oldest_time_that_a_restore_can_go_back_to() {
    let objects = MemoryObjects::new();
    let store = changed_at_ten(objects.clone(), S3Options::default());
    let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
    run(txn.delete(b"a")).unwrap();
    run(txn.commit()).unwrap();
    let emptied = segment_key(store.sequence());
    set_minute(200);
    put(&store, MAIN_BRANCH, b"a", b"3").unwrap();
    run(store.write_checkpoint()).unwrap();
    run(store.reclaim()).unwrap();
    assert!(exists(&objects, &emptied));
    run(store.restore(to_new("fix", 180))).unwrap();
    assert_eq!(get(&store, "fix", b"a"), None);

    // Once that checkpoint is older than the retention, it is what a restore starts from.
    set_minute(300);
    run(store.reclaim()).unwrap();
    assert!(!exists(&objects, &emptied));
    run(store.restore(to_new("later", 250))).unwrap();
    assert_eq!(get(&store, "later", b"a"), Some(b"3".to_vec()));
}

#[test]
fn a_longer_retention_does_not_bring_back_what_was_deleted() {
    let objects = MemoryObjects::new();
    let store = changed_at_ten(objects.clone(), S3Options::default());
    run(store.write_checkpoint()).unwrap();
    set_minute(200);
    assert!(run(store.reclaim()).unwrap() > 0);
    drop(store);
    let options = S3Options {
        retention: Duration::from_secs(24 * 3600),
        ..S3Options::default()
    };
    let store = run(S3Store::open_with(objects, options)).unwrap();
    let error = run(store.restore(to_new("fix", 5))).unwrap_err();
    assert!(error.to_string().contains("deleted"), "{error}");
    run(store.restore(to_new("fix", 100))).unwrap();
    assert_eq!(get(&store, "fix", b"a"), Some(b"2".to_vec()));
}

/// If reclaim stops after any of its requests, no checkpoint is left whose segments are gone. A
/// restore would start from it, and make a branch that nobody can read.
#[test]
fn a_reclaim_that_stops_halfway_leaves_no_checkpoint_without_its_segments() {
    let (mut failed, mut restored) = (0, 0);
    for request in 0..10 {
        let objects = SimObjects::default();
        set_minute(0);
        let store = run(S3Store::open(objects.clone())).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
        run(store.write_checkpoint()).unwrap();
        set_minute(10);
        put(&store, MAIN_BRANCH, b"a", b"2").unwrap();
        run(collect_garbage(&store)).unwrap();
        // Only after the next segment, the first one counts as dead.
        put(&store, MAIN_BRANCH, b"b", b"3").unwrap();
        set_minute(200);
        let failure = Failure {
            when: When::Before,
            is_crash: false,
        };
        objects.plan(objects.requests().len() + request, failure);
        failed += usize::from(run(store.reclaim()).is_err());
        drop(store);
        objects.restart();

        let options = S3Options {
            retention: Duration::from_secs(24 * 3600),
            ..S3Options::default()
        };
        let store = run(S3Store::open_with(objects, options)).unwrap();
        match run(store.restore(to_new("fix", 5))) {
            Ok(_) => {
                assert_eq!(get(&store, "fix", b"a"), Some(b"1".to_vec()));
                restored += 1;
            }
            Err(error) => assert!(error.to_string().contains("deleted"), "{error}"),
        }
    }
    assert!(
        failed > 2 && restored > 0,
        "{failed} failed, {restored} restored"
    );
}

#[test]
fn a_gc_that_runs_during_a_restore_keeps_its_pages() {
    // GC has not forgotten the old page yet, or it has, and a second one runs.
    for forgotten in [false, true] {
        let store = changed_at_ten(MemoryObjects::new(), S3Options::default());
        if !forgotten {
            put(&store, MAIN_BRANCH, b"a", b"3").unwrap();
        }
        set_minute(25);
        let gc = run(store.begin_gc()).unwrap();
        // All that this GC finds.
        let live: HashSet<_> = gc.roots.iter().copied().collect();
        let minute = if forgotten { 5 } else { 15 };
        run(store.restore(to_new("fix", minute))).unwrap();
        run(store.finish_gc(gc, &live)).unwrap();
        store.check();
        let expected: &[u8] = if forgotten { b"1" } else { b"2" };
        assert_eq!(get(&store, "fix", b"a"), Some(expected.to_vec()));
    }
}

#[test]
fn a_gc_that_begins_during_a_restore_keeps_its_pages() {
    let objects = SimObjects::default();
    let store = changed_at_ten(objects.clone(), S3Options::default());
    objects.hold_next_put(Hold::BeforeArriving);
    let mut restoring = pin!(store.restore(to_new("fix", 5)));
    assert!(poll_once(restoring.as_mut()).is_pending());
    // No branch has the old root yet.
    run(collect_garbage(&store)).unwrap();
    run(restoring).unwrap();
    store.check();
    assert_eq!(get(&store, "fix", b"a"), Some(b"1".to_vec()));
}

#[test]
fn gc_keeps_what_a_restore_that_may_not_have_arrived_needs() {
    let objects = SimObjects::default();
    let store = changed_at_ten(objects.clone(), S3Options::default());
    // The first PUT only brings back pages, so nothing has changed yet.
    objects.fail_next_put(Hold::BeforeArriving);
    let result = run(store.restore(to_new("fix", 5)));
    assert!(matches!(result, Err(Error::Io(_))), "{result:?}");
    assert_eq!(run(store.branches()).unwrap(), [MAIN_BRANCH]);
    // Now they are there, so there is only the one that creates the branch.
    run(store.check_newest(Duration::ZERO)).unwrap();
    objects.fail_next_put(Hold::BeforeArriving);
    let result = run(store.restore(to_new("fix", 5)));
    assert!(matches!(result, Err(Error::CommitUnknown)), "{result:?}");
    run(collect_garbage(&store)).unwrap();
    put(&store, MAIN_BRANCH, b"b", b"3").unwrap();
    assert_eq!(get(&store, "fix", b"a"), Some(b"1".to_vec()));
}

/// A page that a commit replaced waits for a snapshot, and a restore gives a branch the root
/// that has it. When the snapshot is gone, it must stay.
#[test]
fn a_restore_keeps_what_a_commit_replaced_and_nothing_had_forgotten_yet() {
    set_minute(0);
    let store = run(S3Store::open(MemoryObjects::new())).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
    set_minute(10);
    let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"2").unwrap();
    run(store.flush_if_due()).unwrap();
    set_minute(20);
    run(store.restore(to_new("fix", 5))).unwrap();
    drop(snapshot);
    run(store.flush_if_due()).unwrap();
    store.check();
    assert_eq!(get(&store, "fix", b"a"), Some(b"1".to_vec()));
    // Neither what a commit replaces in a tree that two branches have now.
    put(&store, "fix", b"a", b"3").unwrap();
    run(store.flush_if_due()).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"2".to_vec()));
    put(&store, MAIN_BRANCH, b"b", b"4").unwrap();
    run(store.restore(to_new("again", 5))).unwrap();
    assert_eq!(get(&store, "again", b"a"), Some(b"1".to_vec()));
}

/// The same, in the middle of a restore: it has looked which pages are there, and no branch
/// has its root yet.
#[test]
fn what_a_restore_has_found_is_not_forgotten_before_a_branch_has_it() {
    let store = run(S3Store::open(MemoryObjects::new())).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
    let old: std::collections::HashMap<_, _> = store.state().pages.clone().into_iter().collect();
    let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"2").unwrap();
    run(store.flush_if_due()).unwrap();
    assert_eq!(mapped(&store), 2);
    let (_protected, missing) = store.bring_back([].into_iter(), old.clone()).unwrap();
    assert!(missing.is_empty());
    drop(snapshot);
    run(store.flush_if_due()).unwrap();
    assert!(old.keys().all(|id| store.state().has_page(*id)));
}

#[test]
fn a_restore_with_a_local_log_survives_a_crash() {
    let directory = TemporaryDirectory::new("log-restore");
    let objects = MemoryObjects::new();
    let store = changed_at_ten(objects.clone(), local(&directory));
    // Not in a segment yet, but a restore to now finds it.
    put(&store, MAIN_BRANCH, b"a", b"3").unwrap();
    run(store.restore(to_new("now", 20))).unwrap();
    assert_eq!(get(&store, "now", b"a"), Some(b"3".to_vec()));
    run(store.restore(to_new("fix", 5))).unwrap();
    drop(store);
    let store = run(S3Store::open_with(objects, local(&directory))).unwrap();
    store.check();
    assert_eq!(get(&store, "fix", b"a"), Some(b"1".to_vec()));
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"3".to_vec()));
}

#[test]
fn sql_restores_a_table_that_lost_its_rows() {
    set_minute(0);
    let database = Database::new(run(S3Store::open(MemoryObjects::new())).unwrap());
    let mut connection = database.connect(MAIN_BRANCH);
    let mut execute = |sql: &str| {
        let result = run(connection.execute(sql, &[]));
        result.map(|result| result.rows).map_err(|e| e.to_string())
    };
    let count = "SELECT count(*) FROM t";
    let is = |count| Ok(vec![vec![Value::Integer(count)]]);
    execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    execute("INSERT INTO t VALUES (1), (2)").unwrap();
    set_minute(10);
    execute("DELETE FROM t").unwrap();
    set_minute(20);
    // The time zone counts.
    let rows = execute("CREATE BRANCH fix FROM main AT '2027-01-15 15:05+07'").unwrap();
    let [Value::Timestamp(last_change)] = rows[0][..] else {
        panic!("{rows:?}");
    };
    assert_eq!(last_change.to_string(), "2027-01-15 08:00:00");
    assert_eq!(execute(count), is(0));
    execute("USE BRANCH fix").unwrap();
    assert_eq!(execute(count), is(2));
    execute("USE BRANCH main").unwrap();
    execute("RESTORE main TO '2027-01-15 08:05' KEEPING \"Before\"").unwrap();
    assert_eq!(execute(count), is(2));
    let branches = execute("SHOW BRANCHES").unwrap();
    let names: Vec<_> = branches.iter().map(|row| row[0].clone()).collect();
    assert_eq!(
        names,
        ["Before", "fix", "main"].map(|n| Value::Text(n.into()))
    );
    execute("DROP BRANCH \"Before\"").unwrap();
    assert!(execute("USE BRANCH before").unwrap_err().contains("before"));
}

/// Objects whose reads take a while, and later ones can be ready first.
#[derive(Clone, Default)]
struct SlowObjects {
    objects: MemoryObjects,
    reads: Arc<Mutex<Reads>>,
}

#[derive(Default)]
struct Reads {
    started: usize,
    now: usize,
    most: usize,
    /// Another server creates this object before or after the next listing of the segments.
    arrives: Option<(bool, String, Vec<u8>)>,
}

impl SlowObjects {
    fn arrive(&self, is_before: bool) {
        let arrives = &mut self.reads.lock().unwrap().arrives;
        if let Some((_, key, bytes)) = arrives.take_if(|(before, ..)| *before == is_before) {
            assert_eq!(
                run(self.objects.put_new(&key, bytes)).unwrap(),
                Put::Created
            );
        }
    }
}

impl ObjectStore for SlowObjects {
    async fn put_new(&self, key: &str, bytes: Vec<u8>) -> crate::Result<Put> {
        self.objects.put_new(key, bytes).await
    }

    async fn get_range(
        &self,
        key: &str,
        start: u64,
        length: u64,
    ) -> crate::Result<Option<Vec<u8>>> {
        let mut polls = {
            let mut reads = self.reads.lock().unwrap();
            reads.started += 1;
            reads.now += 1;
            reads.most = reads.most.max(reads.now);
            8 - reads.started % 7
        };
        poll_fn(|context| {
            polls -= 1;
            if polls == 0 {
                return Poll::Ready(());
            }
            context.waker().wake_by_ref();
            Poll::Pending
        })
        .await;
        self.reads.lock().unwrap().now -= 1;
        self.objects.get_range(key, start, length).await
    }

    async fn list(&self, prefix: &str, after: Option<&str>) -> crate::Result<Vec<String>> {
        if prefix != "segment/" {
            return self.objects.list(prefix, after).await;
        }
        self.arrive(true);
        let keys = self.objects.list(prefix, after).await;
        self.arrive(false);
        keys
    }

    async fn list_sizes(&self, prefix: &str) -> crate::Result<Vec<(String, u64)>> {
        self.objects.list_sizes(prefix).await
    }

    async fn delete(&self, keys: &[String]) -> crate::Result<()> {
        self.objects.delete(keys).await
    }
}

/// The restore began in time, but while it reads, what it needs gets older than the retention, and
/// reclaim runs. That happens at each moment at which the restore waits.
#[test]
fn a_reclaim_during_a_restore_deletes_nothing_that_it_needs() {
    for polls in 1.. {
        let memory = MemoryObjects::new();
        drop(changed_at_ten(memory.clone(), S3Options::default()));
        let objects = SlowObjects {
            objects: memory.clone(),
            ..SlowObjects::default()
        };
        let store = block_on(S3Store::open(objects)).unwrap();
        set_minute(30);
        {
            let mut restoring = pin!(store.restore(to_new("fix", 5)));
            for _ in 0..polls {
                if poll_once(restoring.as_mut()).is_ready() {
                    assert!(polls > 5, "it hardly waited");
                    return;
                }
            }
            set_minute(200);
            block_on(store.reclaim()).unwrap();
            block_on(restoring).unwrap();
        }
        drop(store);
        let store = run(S3Store::open(memory)).unwrap();
        assert_eq!(get(&store, "fix", b"a"), Some(b"1".to_vec()));
    }
}

#[test]
fn opening_and_restoring_read_several_headers_at_the_same_time() {
    let slow = SlowObjects::default();
    set_minute(0);
    let store = run(S3Store::open(slow.objects.clone())).unwrap();
    for i in 0..60u8 {
        set_minute(i.into());
        put(&store, MAIN_BRANCH, b"a", &[i]).unwrap();
    }
    drop(store);
    let segments = slow.objects.keys().len();
    let gets = slow.objects.requests().gets;
    let store = block_on(S3Store::open(slow.clone())).unwrap();
    store.check();
    assert_eq!(slow.reads.lock().unwrap().most, AT_ONCE);
    // One for each, and one to see that there are no more.
    assert_eq!(slow.objects.requests().gets - gets, segments as u64 + 1);

    slow.reads.lock().unwrap().most = 0;
    block_on(store.restore(to_new("fix", 40))).unwrap();
    assert_eq!(slow.reads.lock().unwrap().most, AT_ONCE);
    drop(store);
    let store = run(S3Store::open(slow.objects)).unwrap();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(vec![59]));
    assert_eq!(get(&store, "fix", b"a"), Some(vec![40]));
}

/// This used to say that a segment is missing, although nothing was wrong.
#[test]
fn a_segment_that_arrives_during_opening_is_read() {
    for is_before in [true, false] {
        let slow = SlowObjects::default();
        let store = run(S3Store::open(slow.objects.clone())).unwrap();
        for i in 0..5u8 {
            put(&store, MAIN_BRANCH, &[i], b"value").unwrap();
        }
        let key = segment_key(store.sequence());
        drop(store);
        let bytes = run(slow.objects.get(&key)).unwrap().unwrap();
        run(slow.objects.delete(std::slice::from_ref(&key))).unwrap();
        slow.reads.lock().unwrap().arrives = Some((is_before, key, bytes));
        let store = block_on(S3Store::open(slow.clone())).unwrap();
        assert!(slow.reads.lock().unwrap().arrives.is_none());
        drop(store);
        let store = run(S3Store::open(slow.objects)).unwrap();
        assert_eq!(get(&store, MAIN_BRANCH, &[4]), Some(b"value".to_vec()));
    }
}

/// The database as another machine finds it, which has nothing but the objects.
fn elsewhere(objects: &MemoryObjects) -> S3Store<MemoryObjects> {
    let store = run(S3Store::open(objects.copy())).unwrap();
    store.check();
    store
}

#[test]
fn a_flush_leaves_out_what_was_replaced_since_the_last_one() {
    let directory = TemporaryDirectory::new("log-replaced");
    let objects = MemoryObjects::new();
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    for i in 0..100u8 {
        put(&store, MAIN_BRANCH, b"a", &[i; 100]).unwrap();
    }
    assert!(run(store.flush()).unwrap());
    // Nothing needs the others, so they do not wait for GC.
    assert_eq!(store.flushed(), (1, 0));
    assert_eq!(run(store.used_pages()).unwrap(), 1);
    // The newest one is in a segment now, so this flush must not look for it.
    put(&store, MAIN_BRANCH, b"b", b"1").unwrap();
    put(&store, MAIN_BRANCH, b"b", b"2").unwrap();
    assert!(run(store.flush()).unwrap());
    assert_eq!(store.flushed().0, 1);
    store.check();
    let other = elsewhere(&objects);
    assert_eq!(get(&other, MAIN_BRANCH, b"a"), Some(vec![99; 100]));
    assert_eq!(get(&other, MAIN_BRANCH, b"b"), Some(b"2".to_vec()));
}

/// Not replaced as far as the new branch is concerned.
#[test]
fn a_flush_has_the_pages_of_a_branch_that_was_made_in_between() {
    let directory = TemporaryDirectory::new("log-replaced-branch");
    let objects = MemoryObjects::new();
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"old").unwrap();
    run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"new").unwrap();
    run(store.flush()).unwrap();
    let other = elsewhere(&objects);
    assert_eq!(get(&other, "dev", b"a"), Some(b"old".to_vec()));
    assert_eq!(get(&other, MAIN_BRANCH, b"a"), Some(b"new".to_vec()));
}

#[test]
fn a_snapshot_can_read_what_a_flush_left_out() {
    let directory = TemporaryDirectory::new("log-replaced-snapshot");
    let store = run(S3Store::open_with(MemoryObjects::new(), local(&directory))).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"0").unwrap();
    let old = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
    for i in 1..5u8 {
        put(&store, MAIN_BRANCH, b"a", &[i]).unwrap();
        // The snapshot only keeps what the first of these left out.
        run(store.flush()).unwrap();
        run(collect_garbage(&store)).unwrap();
        store.check();
        assert_eq!(store.flushed().1, 1);
        assert_eq!(run(read_all(&old)).unwrap()[b"a".as_slice()], b"0");
    }
    drop(old);
    assert!(!run(store.flush_if_due()).unwrap());
    assert_eq!(store.flushed().1, 0);
}

/// A GC reads the roots that were pinned when it began, also once their pins are gone.
#[test]
fn a_gc_can_read_what_a_flush_left_out() {
    let directory = TemporaryDirectory::new("log-replaced-gc");
    let store = run(S3Store::open_with(MemoryObjects::new(), local(&directory))).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"old").unwrap();
    let old = run(store.root(MAIN_BRANCH)).unwrap();
    let page = old.page.unwrap();
    put(&store, MAIN_BRANCH, b"a", b"new").unwrap();
    let gc = run(store.begin_gc()).unwrap();
    assert!(gc.roots.contains(&page));
    drop(old);
    run(store.flush()).unwrap();
    assert!(run(store.read(&[page])).is_ok());
    drop(gc);
    run(store.flush_if_due()).unwrap();
    assert!(matches!(
        run(store.read(&[page])),
        Err(Error::PageNotFound(_))
    ));
}

/// Random commits with splits, merges and large values, and branches, flushes, GCs and
/// snapshots in between. After each flush, the objects alone must have every branch.
#[test]
fn the_objects_have_everything_after_each_flush() {
    let mut left_out_and_needed = 0;
    for seed in 0..25 {
        let mut random = Random::from_seed(seed);
        let directory = TemporaryDirectory::new("log-replaced-random");
        let objects = MemoryObjects::new();
        let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
        type Records = BTreeMap<Vec<u8>, Vec<u8>>;
        let mut branches = BTreeMap::from([(MAIN_BRANCH.to_owned(), Records::new())]);
        let mut snapshots = Vec::new();
        for step in 0..120 {
            let index = random.below(branches.len());
            let name = branches.keys().nth(index).unwrap().clone();
            match random.below(20) {
                0 | 1 if branches.len() < 4 => {
                    let new = format!("branch{step}");
                    run(store.create_branch(&new, &name)).unwrap();
                    branches.insert(new, branches[&name].clone());
                }
                2 if name != MAIN_BRANCH => {
                    run(store.delete_branch(&name)).unwrap();
                    branches.remove(&name);
                }
                3..=5 => {
                    run(store.flush()).unwrap();
                    left_out_and_needed += store.flushed().1;
                    let other = elsewhere(&objects);
                    for (name, records) in &branches {
                        let snapshot = run(Snapshot::open(&other, name)).unwrap();
                        assert!(run(read_all(&snapshot)).unwrap() == *records, "seed {seed}");
                    }
                }
                6 => {
                    run(collect_garbage(&store)).unwrap();
                }
                7 | 8 => {
                    let snapshot = run(Snapshot::open(&store, &name)).unwrap();
                    snapshots.push((snapshot, branches[&name].clone()));
                }
                9 if !snapshots.is_empty() => {
                    drop(snapshots.swap_remove(random.below(snapshots.len())));
                }
                _ => {
                    let records = branches.get_mut(&name).unwrap();
                    let mut txn = run(WriteTxn::begin(&store, &name)).unwrap();
                    for _ in 0..random.below(12) {
                        let (key, value) = (random.bytes(4), random.bytes(3_000));
                        run(txn.put(&key, &value)).unwrap();
                        records.insert(key, value);
                    }
                    let few = random.below(3) == 0;
                    while !records.is_empty() && (few && records.len() > 3 || random.below(3) == 0)
                    {
                        let key = records.keys().nth(random.below(records.len())).unwrap();
                        let key = key.clone();
                        run(txn.delete(&key)).unwrap();
                        records.remove(&key);
                    }
                    run(txn.commit()).unwrap();
                }
            }
            store.check();
            for (snapshot, records) in &snapshots {
                assert!(run(read_all(snapshot)).unwrap() == *records, "seed {seed}");
            }
        }
    }
    assert!(left_out_and_needed > 20, "{left_out_and_needed}");
}

/// Changes `a` to 1, 2, ... at the minutes 1, 2, ..., and flushes at some of them.
fn change_each_minute<O: ObjectStore>(store: &S3Store<O>, minutes: u8, flush_at: &[u8]) {
    for minute in 1..=minutes {
        set_minute(minute.into());
        put(store, MAIN_BRANCH, b"a", &[minute]).unwrap();
        if flush_at.contains(&minute) {
            run(store.flush()).unwrap();
        }
    }
}

/// Restores to each minute, and to half a minute after it.
fn check_each_minute<O: ObjectStore>(store: &S3Store<O>, minutes: u8) {
    for minute in 1..=minutes {
        for later in [0, MINUTE / 2] {
            let name = format!("at{minute}-{later}");
            let mut restore = to_new(&name, minute.into());
            restore.time += later;
            assert_eq!(
                run(store.restore(restore)).unwrap(),
                at_minute(minute.into())
            );
            assert_eq!(get(store, &name, b"a"), Some(vec![minute]));
            store.check();
        }
    }
}

#[test]
fn a_restore_finds_every_commit_between_two_flushes() {
    let directory = TemporaryDirectory::new("history");
    let objects = MemoryObjects::new();
    set_minute(0);
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    change_each_minute(&store, 12, &[4, 5, 9]);
    set_minute(13);
    check_each_minute(&store, 12);
    // Also after GC, for another machine, and once what was restored is in a segment.
    run(collect_garbage(&store)).unwrap();
    run(store.flush()).unwrap();
    let other = elsewhere(&objects);
    for minute in 1..=12 {
        assert_eq!(
            get(&other, &format!("at{minute}-0"), b"a"),
            Some(vec![minute])
        );
    }
    run(other.restore(to_new("other", 3))).unwrap();
    assert_eq!(get(&other, "other", b"a"), Some(vec![3]));
}

/// What was in the log at a crash is uploaded when the database is opened, also as history.
#[test]
fn a_restore_finds_the_commits_from_before_a_crash() {
    let directory = TemporaryDirectory::new("history-crash");
    let objects = MemoryObjects::new();
    set_minute(0);
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    change_each_minute(&store, 8, &[3]);
    drop(store);
    set_minute(9);
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    check_each_minute(&store, 8);
}

/// A flush whose log did not arrive leaves it to the next one.
/// After it is deleted, the branches are what the last flush has, so opening finds nothing to
/// do in the log. But its pages are in the history, so nothing else can have their IDs.
#[test]
fn a_restore_finds_a_branch_that_was_deleted_before_a_crash() {
    let directory = TemporaryDirectory::new("log-deleted-branch");
    let objects = MemoryObjects::new();
    set_minute(0);
    {
        let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
        put(&store, MAIN_BRANCH, b"a", b"main").unwrap();
        run(store.flush()).unwrap();
        set_minute(5);
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        put(&store, "dev", b"a", b"dev").unwrap();
        set_minute(10);
        run(store.delete_branch("dev")).unwrap();
        // A crash: no flush.
    }
    let store = run(S3Store::open_with(objects, local(&directory))).unwrap();
    set_minute(15);
    put(&store, MAIN_BRANCH, b"a", b"after").unwrap();
    let restore = Restore {
        from: "dev",
        time: at_minute(7),
        to: RestoreTo::New("back"),
    };
    run(store.restore(restore)).unwrap();
    store.check();
    assert_eq!(get(&store, "back", b"a"), Some(b"dev".to_vec()));
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"after".to_vec()));
    // Nor does what comes after it write over it.
    put(&store, MAIN_BRANCH, b"a", b"later").unwrap();
    run(store.flush()).unwrap();
    store.check();
    assert_eq!(get(&store, "back", b"a"), Some(b"dev".to_vec()));
}

#[test]
fn a_log_that_could_not_be_uploaded_is_uploaded_later() {
    let directory = TemporaryDirectory::new("history-failed");
    let objects = SimObjects::default();
    set_minute(0);
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    change_each_minute(&store, 3, &[]);
    objects.fail_puts_of("log/", Hold::BeforeArriving, 1);
    // The segment arrived, so nothing is wrong for the database.
    assert!(run(store.flush()).unwrap());
    assert!(run(objects.list("log/", None)).unwrap().is_empty());
    change_each_minute_from(&store, 4, 6);
    run(store.flush()).unwrap();
    assert_eq!(run(objects.list("log/", None)).unwrap().len(), 1);
    set_minute(7);
    check_each_minute(&store, 6);
}

fn change_each_minute_from<O: ObjectStore>(store: &S3Store<O>, first: u8, last: u8) {
    for minute in first..=last {
        set_minute(minute.into());
        put(store, MAIN_BRANCH, b"a", &[minute]).unwrap();
    }
}

/// The next flush must not leave out what a restore brought back, although it was replaced.
#[test]
fn what_a_restore_brought_back_is_flushed() {
    let directory = TemporaryDirectory::new("history-flushed");
    let objects = MemoryObjects::new();
    set_minute(0);
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    change_each_minute(&store, 3, &[]);
    // Holds what the flush of the restore leaves out.
    set_minute(1);
    let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
    change_each_minute_from(&store, 4, 5);
    set_minute(6);
    for minute in [2, 3, 4] {
        let to = RestoreTo::Same { keeping: None };
        run(store.restore(Restore {
            to,
            ..to_new("", minute)
        }))
        .unwrap();
        put(&store, MAIN_BRANCH, b"b", b"after").unwrap();
        run(store.flush()).unwrap();
        store.check();
        let expected = Some(vec![minute as u8]);
        assert_eq!(get(&elsewhere(&objects), MAIN_BRANCH, b"a"), expected);
        set_minute(6);
    }
    assert_eq!(run(read_all(&snapshot)).unwrap()[b"a".as_slice()], [3]);
}

#[test]
fn reclaim_deletes_the_logs_that_no_restore_can_need() {
    let directory = TemporaryDirectory::new("history-reclaim");
    let objects = MemoryObjects::new();
    set_minute(0);
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    change_each_minute(&store, 30, &[10, 20, 30]);
    let logs = || run(objects.list("log/", None)).unwrap().len();
    assert_eq!(logs(), 3);
    // The retention is an hour, so this can still go back to minute 15.
    set_minute(75);
    run(store.reclaim()).unwrap();
    assert_eq!(logs(), 2);
    for minute in [15, 19, 25] {
        let name = format!("at{minute}");
        run(store.restore(to_new(&name, minute))).unwrap();
        assert_eq!(get(&store, &name, b"a"), Some(vec![minute as u8]));
    }
    set_minute(200);
    run(store.reclaim()).unwrap();
    // Only that of the restores, which were flushed before minute 200, and that is too old too.
    assert_eq!(logs(), 0);
}

/// Random commits, branches, flushes, crashes, GCs and restores, at a new time each, while
/// some uploads of a log fail. Then a
/// restore to any time must give exactly what the branch had, and nothing near it. Returns how
/// many restores there were, and how many of them changed something.
fn restore_to_random_times(seed: u64) -> (usize, usize) {
    type Records = BTreeMap<Vec<u8>, Vec<u8>>;
    let (mut went_back, mut restored) = (0, 0);
    let mut random = Random::from_seed(seed);
    let directory = TemporaryDirectory::new("history-random");
    let objects = SimObjects::default();
    set_minute(0);
    let options = || S3Options {
        checkpoint_every: 2,
        ..local(&directory)
    };
    let open = || run(S3Store::open_with(objects.clone(), options())).unwrap();
    let mut store = Some(open());
    let mut branches = BTreeMap::from([(MAIN_BRANCH.to_owned(), Records::new())]);
    let mut history = vec![(at_minute(0), branches.clone())];
    for step in 1..100 {
        let time = at_minute(0) + step * 10;
        CLOCK.set(Some(time));
        let db = store.as_ref().unwrap();
        let name = branches.keys().nth(random.below(branches.len())).unwrap();
        let name = name.clone();
        let new = format!("branch{step}");
        if random.below(4) == 0 {
            let when = [Hold::BeforeArriving, Hold::AfterArriving][random.below(2)];
            objects.fail_puts_of("log/", when, 1);
        }
        let mut changed = true;
        match random.below(22) {
            0 | 1 if branches.len() < 4 => {
                run(db.create_branch(&new, &name)).unwrap();
                branches.insert(new, branches[&name].clone());
            }
            2 if name != MAIN_BRANCH => {
                run(db.delete_branch(&name)).unwrap();
                branches.remove(&name);
            }
            3 | 4 => {
                run(db.flush()).unwrap();
                changed = false;
            }
            5 | 20 | 21 => {
                run(collect_garbage(db)).unwrap();
                changed = false;
            }
            6 => {
                drop(store.take());
                store = Some(open());
                changed = false;
            }
            7..=10 => {
                let index = random.below(history.len());
                let (since, then) = history[index].clone();
                // Up to just before the next change.
                let end = history.get(index + 1).map_or(time, |(next, _)| *next);
                let at = since + random.below((end - since).max(1) as usize) as u64;
                let restore = Restore {
                    from: &name,
                    time: at,
                    to: match branches.len() < 4 {
                        true => RestoreTo::New(&new),
                        false => RestoreTo::Same { keeping: None },
                    },
                };
                let result = run(db.restore(restore));
                let Some(records) = then.get(&name) else {
                    assert!(
                        matches!(result, Err(Error::BranchNotFound(_))),
                        "seed {seed}"
                    );
                    continue;
                };
                assert_eq!(result.unwrap(), since, "seed {seed}, step {step}");
                restored += 1;
                went_back += usize::from(branches.get(&name) != Some(records));
                let target = if branches.len() < 4 { new } else { name };
                branches.insert(target, records.clone());
            }
            _ => {
                let records = branches.get_mut(&name).unwrap();
                let mut txn = run(WriteTxn::begin(db, &name)).unwrap();
                for _ in 0..=random.below(8) {
                    let (key, value) = (random.bytes(4), random.bytes(3_000));
                    run(txn.put(&key, &value)).unwrap();
                    records.insert(key, value);
                }
                for _ in 0..random.below(8).min(records.len()) {
                    let key = records.keys().nth(random.below(records.len())).unwrap();
                    let key = key.clone();
                    run(txn.delete(&key)).unwrap();
                    records.remove(&key);
                }
                let before = *run(db.root(&name)).unwrap();
                // Nothing, if it deleted all that it put.
                changed = run(txn.commit()).unwrap() != before;
            }
        }
        if changed {
            history.push((time, branches.clone()));
        }
        let db = store.as_ref().unwrap();
        db.check();
        assert!(read_branches(db) == branches, "seed {seed}, step {step}");
        if step % 25 == 0 {
            run(db.flush()).unwrap();
            assert!(
                read_branches(&elsewhere(&objects.objects)) == branches,
                "seed {seed}"
            );
        }
    }
    (restored, went_back)
}

#[test]
fn a_restore_gives_exactly_what_there_was_at_any_time() {
    let (mut restored, mut went_back) = (0, 0);
    // The last one found that opening a database counted as a change. See lesson 034.
    for seed in (0..40).chain([1798276658759180059]) {
        let counts = with_seed(seed, || restore_to_random_times(seed));
        restored += counts.0;
        went_back += counts.1;
    }
    assert!(restored > 300 && went_back > 200, "{restored}, {went_back}");
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn a_restore_gives_exactly_what_there_was_at_any_time_with_new_seeds() {
    for_long(|seed| {
        restore_to_random_times(seed);
    });
}

/// Opening writes a segment, and a checkpoint can come right after it.
#[test]
fn opening_is_not_a_change_that_a_restore_finds() {
    let objects = MemoryObjects::new();
    let open = |minute| {
        set_minute(minute);
        run(S3Store::open_with(objects.clone(), S3Options::default())).unwrap()
    };
    put(&open(0), MAIN_BRANCH, b"a", b"1").unwrap();
    // The first checkpoint is made from segments, and the second from the first.
    for (minute, name) in [(2, "first"), (6, "second")] {
        drop(open(minute));
        let store = open(minute + 1);
        run(store.write_checkpoint()).unwrap();
        set_minute(minute + 3);
        let changed = match name {
            "first" => 0,
            _ => 5, // When the first restore made its branch.
        };
        let restore = to_new(name, minute + 2);
        assert_eq!(run(store.restore(restore)).unwrap(), at_minute(changed));
        assert_eq!(get(&store, name, b"a"), Some(b"1".to_vec()));
    }
}

/// The flush that a restore begins with must also upload its log.
#[test]
fn a_restore_is_exact_or_fails_if_the_log_cannot_be_uploaded() {
    let directory = TemporaryDirectory::new("history-exact");
    let objects = SimObjects::default();
    set_minute(0);
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    change_each_minute(&store, 5, &[]);
    set_minute(6);
    objects.fail_puts_of("log/", Hold::BeforeArriving, 1);
    assert_eq!(run(store.restore(to_new("old", 2))).unwrap(), at_minute(2));
    assert_eq!(get(&store, "old", b"a"), Some(vec![2]));

    set_minute(7);
    put(&store, MAIN_BRANCH, b"a", &[7]).unwrap();
    put(&store, MAIN_BRANCH, b"a", &[8]).unwrap();
    set_minute(9);
    // Both the flush and the restore try.
    objects.fail_puts_of("log/", Hold::BeforeArriving, 2);
    let error = run(store.restore(to_new("older", 7))).unwrap_err();
    assert!(is_simulated(&error), "{error}");
    assert_eq!(
        run(store.restore(to_new("older", 7))).unwrap(),
        at_minute(7)
    );
    assert_eq!(get(&store, "older", b"a"), Some(vec![8]));
}

/// A log that is uploaded later than its flush keeps the number of that flush. A restore uploads
/// it after its own flush, and a commit and a compaction can come in between. With the number of
/// the newest segment, a restore took it for the changes after the flush, and had none of them.
#[test]
fn a_log_that_is_uploaded_late_is_not_taken_for_later_changes() {
    let directory = TemporaryDirectory::new("history-late");
    let objects = SimObjects::default();
    set_minute(0);
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    change_each_minute(&store, 1, &[]);
    set_minute(2);
    objects.fail_puts_of("log/", Hold::BeforeArriving, 1);
    run(store.flush()).unwrap();
    set_minute(3);
    put(&store, MAIN_BRANCH, b"a", &[3]).unwrap();
    set_minute(4);
    // A segment that is no flush, as of a compaction.
    let pages = {
        let state = store.state();
        let pages = state.pages.iter();
        pages.map(|(id, location)| (*id, *location)).collect()
    };
    assert!(run(store.move_pages(pages)).unwrap() > 0);
    // What a restore does once it has the turn again.
    run(store.upload_log()).unwrap();

    set_minute(5);
    for (name, minute) in [("first", 1), ("flushed", 2), ("second", 3), ("moved", 4)] {
        let changed = at_minute(if minute < 3 { 1 } else { 3 });
        assert_eq!(run(store.restore(to_new(name, minute))).unwrap(), changed);
        let value = if minute < 3 { 1 } else { 3 };
        assert_eq!(get(&store, name, b"a"), Some(vec![value]));
    }
    store.check();
}

/// GC must not forget the pages of a branch that a restore made and that no segment had yet:
/// another restore can go back to when it was there. Also if a crash came in between, and the
/// branch is gone again, so that nothing seems to be in the log.
#[test]
fn gc_keeps_what_a_branch_of_a_restore_had_before_the_next_flush() {
    for (is_deleted, crashes) in [(false, false), (true, false), (false, true), (true, true)] {
        let directory = TemporaryDirectory::new("history-gc");
        let objects = MemoryObjects::new();
        let open = || run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
        set_minute(0);
        let mut store = open();
        change_each_minute(&store, 2, &[1, 2]);
        set_minute(4);
        run(store.restore(to_new("old", 1))).unwrap();
        set_minute(5);
        if is_deleted {
            run(store.delete_branch("old")).unwrap();
        } else {
            put(&store, "old", b"a", b"later").unwrap();
        }
        if crashes {
            drop(store);
            store = open();
        }
        set_minute(6);
        run(collect_garbage(&store)).unwrap();
        set_minute(7);
        let again = Restore {
            from: "old",
            ..to_new("again", 4)
        };
        run(store.restore(again)).unwrap();
        assert_eq!(get(&store, "again", b"a"), Some(vec![1]));
        store.check();
    }
}

/// In a directory, the log becomes an object without a copy, also while a snapshot reads it.
#[test]
fn a_restore_finds_every_commit_in_a_directory() {
    let directory = TemporaryDirectory::new("history-directory");
    let log = TemporaryDirectory::new("history-directory-log");
    let objects = DirObjects::open(directory.path()).unwrap();
    let open = || run(S3Store::open_with(objects.clone(), local(&log))).unwrap();
    set_minute(0);
    let store = open();
    change_each_minute(&store, 6, &[2, 4]);
    let snapshot = run(Snapshot::open(&store, MAIN_BRANCH)).unwrap();
    set_minute(7);
    check_each_minute(&store, 6);
    assert_eq!(run(read_all(&snapshot)).unwrap()[b"a".as_slice()], [6]);
    drop(snapshot);
    drop(store);
    let store = open();
    set_minute(8);
    run(store.restore(to_new("again", 3))).unwrap();
    assert_eq!(get(&store, "again", b"a"), Some(vec![3]));
}

/// Reclaim deletes the log of a time before the segments around it. A restore to that time must
/// not take the segment before it instead.
#[test]
fn a_restore_with_a_longer_retention_says_that_the_log_is_deleted() {
    let directory = TemporaryDirectory::new("history-longer");
    let objects = MemoryObjects::new();
    let open = |hours: u64| {
        let options = S3Options {
            retention: Duration::from_secs(hours * 3600),
            ..local(&directory)
        };
        run(S3Store::open_with(objects.clone(), options)).unwrap()
    };
    set_minute(0);
    let store = open(1);
    change_each_minute(&store, 2, &[2]);
    run(store.write_checkpoint()).unwrap();
    change_each_minute_from(&store, 3, 9);
    run(store.flush()).unwrap();
    change_each_minute_from(&store, 10, 12);
    run(store.flush()).unwrap();
    set_minute(70);
    assert!(run(store.reclaim()).unwrap() > 0);
    drop(store);

    let store = open(10);
    run(store.measure()).unwrap();
    // The page of the server shows this, so it must work.
    assert_eq!(store.status().oldest_restore, Some(at_minute(9)));
    for minute in 3..=8 {
        let error = run(store.restore(to_new("old", minute))).unwrap_err();
        assert!(error.to_string().contains("deleted"), "{error}");
    }
    // A segment has these, or a log that is still there.
    for minute in [2, 9, 10, 11, 12] {
        let name = format!("at{minute}");
        let changed = run(store.restore(to_new(&name, minute))).unwrap();
        assert_eq!(changed, at_minute(minute));
        assert_eq!(get(&store, &name, b"a"), Some(vec![minute as u8]));
    }
}

/// With several threads, a commit and a GC can come after a flush has taken what it saves, and
/// before its segment is known. The segment must have all pages of its branches.
#[test]
fn gc_keeps_what_a_flush_has_just_taken() {
    let directory = TemporaryDirectory::new("flush-taken");
    let objects = MemoryObjects::new();
    let store = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    put(&store, MAIN_BRANCH, b"a", b"1").unwrap();
    let taken = run(store.take_for_flush()).unwrap().unwrap();
    put(&store, MAIN_BRANCH, b"a", b"2").unwrap();
    run(collect_garbage(&store)).unwrap();
    run(store.send_flush(taken)).unwrap();
    // GC reads the tree of the newest segment.
    run(collect_garbage(&store)).unwrap();
    store.check();
    assert_eq!(get(&store, MAIN_BRANCH, b"a"), Some(b"2".to_vec()));
    // The disk is lost.
    let other = elsewhere(&objects);
    assert_eq!(get(&other, MAIN_BRANCH, b"a"), Some(b"1".to_vec()));
}

/// A server that was replaced does not know that yet. The log of the new one has pages with IDs
/// that the old one uses too, for something else.
#[test]
fn a_restore_does_not_read_the_log_of_a_server_that_took_over() {
    let directory = TemporaryDirectory::new("restore-replaced");
    let objects = MemoryObjects::new();
    set_minute(0);
    let old = run(S3Store::open_with(objects.clone(), local(&directory))).unwrap();
    change_each_minute(&old, 2, &[2]);
    let new_directory = TemporaryDirectory::new("restore-replaced-new");
    let new = run(S3Store::open_with(objects, local(&new_directory))).unwrap();
    set_minute(3);
    put(&new, MAIN_BRANCH, b"a", b"new").unwrap();
    run(new.flush()).unwrap();
    set_minute(4);
    run(old.restore(to_new("copy", 4))).unwrap();
    assert_eq!(get(&old, "copy", b"a"), Some(vec![2]));
}
