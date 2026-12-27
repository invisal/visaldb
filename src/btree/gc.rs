use std::collections::HashSet;

use super::{load, node::Node};
use crate::store::{PageId, PageStore, Result};

/// Frees all pages that no branch, snapshot or transaction can reach, so that
/// new pages can use their space. Returns the number of pages freed.
///
/// Reads and writes can continue while this runs. A `Database` calls it when
/// there is enough to free.
pub async fn collect_garbage<S: PageStore>(store: &S) -> Result<u64> {
    let gc = store.begin_gc().await?;
    let live = find_live(store, &gc.roots).await?;
    store.finish_gc(gc, &live).await
}

/// Like `collect_garbage`, but returns the number of pages that are in use.
pub(crate) async fn collect_and_count_live<S: PageStore>(store: &S) -> Result<u64> {
    let gc = store.begin_gc().await?;
    let live = find_live(store, &gc.roots).await?;
    store.finish_gc(gc, &live).await?;
    Ok(live.len() as u64)
}

/// Returns all pages reachable from `roots`.
async fn find_live<S: PageStore>(store: &S, roots: &[PageId]) -> Result<HashSet<PageId>> {
    let mut live = HashSet::new();
    let mut to_read: Vec<_> = roots.iter().map(|id| (*id, None)).collect();
    while let Some((id, level)) = to_read.pop() {
        if !live.insert(id) {
            continue; // Shared with a tree we have already been through.
        }
        match load(store, id, level).await? {
            Node::Leaf(leaf) => {
                let leaf = leaf.view();
                for overflow in (0..leaf.len()).filter_map(|i| leaf.overflow(i)) {
                    let first = overflow.first.0;
                    live.extend((first..first + overflow.page_count()).map(PageId));
                }
            }
            Node::Internal(node) => {
                let node = node.view();
                let level = node.level() - 1;
                for child in (0..node.len()).map(|i| node.get(i).1) {
                    if level == 0 && child.summary.no_overflow {
                        // This leaf points to nothing, so do not read it.
                        live.insert(child.page);
                    } else {
                        to_read.push((child.page, Some(level)));
                    }
                }
            }
        }
    }
    Ok(live)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        btree::{Snapshot, WriteTxn},
        store::{MAIN_BRANCH, MemoryStore},
        test_util::{CountingStore, Random, for_long, read_all, run},
    };

    type Records = BTreeMap<Vec<u8>, Vec<u8>>;

    fn read(snapshot: &Snapshot<MemoryStore>) -> Records {
        run(read_all(snapshot)).unwrap()
    }

    fn open<'a>(store: &'a MemoryStore, branch: &str) -> Snapshot<'a, MemoryStore> {
        run(Snapshot::open(store, branch)).unwrap()
    }

    /// Starts a transaction with random changes, some of them large values.
    fn change<'a>(
        store: &'a MemoryStore,
        branch: &str,
        records: &mut Records,
        random: &mut Random,
    ) -> WriteTxn<'a, MemoryStore> {
        let mut txn = run(WriteTxn::begin(store, branch)).unwrap();
        for _ in 0..random.below(30) {
            let (key, value) = (random.bytes(6), random.bytes(6_000));
            run(txn.put(&key, &value)).unwrap();
            records.insert(key, value);
        }
        for _ in 0..random.below(20).min(records.len()) {
            let index = random.below(records.len());
            let key = records.keys().nth(index).unwrap().clone();
            assert!(run(txn.delete(&key)).unwrap());
            records.remove(&key);
        }
        txn
    }

    /// Returns how many pages were freed.
    fn collect_between_random_changes(mut random: Random) -> u64 {
        let store = MemoryStore::new();
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        let mut branches = BTreeMap::from([(MAIN_BRANCH, Records::new()), ("dev", Records::new())]);
        let mut snapshots = vec![];
        let mut freed = 0;

        for round in 0..200 {
            let branch = if random.below(2) == 0 {
                MAIN_BRANCH
            } else {
                "dev"
            };
            let records = branches.get_mut(branch).unwrap();

            // Run the steps of a GC at random moments around two transactions.
            let when = [random.below(5), random.below(5), random.below(5)];
            let (begin_at, find_at, finish_at) = {
                let mut when = when;
                when.sort();
                (when[0], when[1], when[2])
            };
            let (mut gc, mut live, mut txn) = (None, None, None);
            for step in 0..5 {
                if step == begin_at {
                    gc = Some(run(store.begin_gc()).unwrap());
                }
                if step == find_at {
                    let roots = &gc.as_ref().unwrap().roots;
                    live = Some(run(find_live(&store, roots)).unwrap());
                }
                if step == finish_at {
                    let live = live.take().unwrap();
                    freed += run(store.finish_gc(gc.take().unwrap(), &live)).unwrap();
                }
                match step {
                    0 | 2 => txn = Some(change(&store, branch, records, &mut random)),
                    1 | 3 => drop(run(txn.take().unwrap().commit()).unwrap()),
                    _ => {}
                }
            }

            if random.below(3) == 0 {
                snapshots.push((open(&store, branch), records.clone()));
            }
            if snapshots.len() > 4 {
                snapshots.remove(random.below(4));
            }
            for (branch, records) in &branches {
                assert!(read(&open(&store, branch)) == *records, "round {round}");
            }
            for (snapshot, records) in &snapshots {
                assert!(read(snapshot) == *records, "round {round}");
            }
        }

        // With nothing else going on, only reachable pages must be left.
        run(collect_garbage(&store)).unwrap();
        let roots = run(store.begin_gc()).unwrap().roots.clone();
        let live = run(find_live(&store, &roots)).unwrap();
        assert_eq!(store.page_count(), live.len());
        assert_eq!(run(collect_garbage(&store)).unwrap(), 0);
        freed
    }

    #[test]
    fn gc_frees_exactly_the_unreachable_pages() {
        assert!(collect_between_random_changes(Random(1)) > 1_000);
    }

    #[test]
    #[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
    fn gc_frees_exactly_the_unreachable_pages_with_new_seeds() {
        for_long(|seed| {
            collect_between_random_changes(Random::from_seed(seed));
        });
    }

    #[test]
    fn deleted_branch_is_freed_once_nothing_uses_it() {
        let store = MemoryStore::new();
        let mut random = Random(1);
        run(store.create_branch("dev", MAIN_BRANCH)).unwrap();
        let mut records = Records::new();
        let txn = change(&store, "dev", &mut records, &mut random);
        run(txn.commit()).unwrap();
        let snapshot = open(&store, "dev");

        run(store.delete_branch("dev")).unwrap();
        assert!(run(Snapshot::open(&store, "dev")).is_err());
        assert_eq!(run(collect_garbage(&store)).unwrap(), 0);
        assert!(read(&snapshot) == records);

        drop(snapshot);
        assert!(run(collect_garbage(&store)).unwrap() > 0);
        assert_eq!(store.page_count(), 0);
    }

    #[test]
    fn cursor_keeps_its_pages_without_its_snapshot() {
        let store = MemoryStore::new();
        let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        for i in 0..1_000u32 {
            run(txn.put(&i.to_be_bytes(), &[1; 100])).unwrap();
        }
        run(txn.commit()).unwrap();
        let mut cursor = run(open(&store, MAIN_BRANCH).scan(..)).unwrap();

        let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        for i in 0..1_000u32 {
            run(txn.delete(&i.to_be_bytes())).unwrap();
        }
        run(txn.commit()).unwrap();

        assert_eq!(run(collect_garbage(&store)).unwrap(), 0);
        let mut count = 0;
        while run(cursor.next()).unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, 1_000);
        drop(cursor);
        run(collect_garbage(&store)).unwrap();
        assert_eq!(store.page_count(), 0);
    }

    #[test]
    fn leaves_without_overflow_are_not_read() {
        let store = CountingStore::default();
        let mut txn = run(WriteTxn::begin(&store, MAIN_BRANCH)).unwrap();
        for i in 0..10_000u64 {
            run(txn.put(&i.to_be_bytes(), &[7; 100])).unwrap();
        }
        run(txn.commit()).unwrap();

        // Of the 286 leaves and 3 internal nodes, only the latter are read. The keys of the
        // internal nodes store their start once, so there is one node less than without.
        assert_eq!(store.inner.page_count(), 289);
        assert_eq!(run(collect_garbage(&store)).unwrap(), 0);
        assert_eq!(store.take_reads(), 3);
    }

    /// Multi-threaded async runtimes can only run futures that are `Send`.
    #[test]
    fn futures_are_send() {
        fn assert_send(_: impl Send) {}
        assert_send(collect_garbage(&MemoryStore::new()));
    }
}
