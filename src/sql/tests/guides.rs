//! The examples of the guides are run, so that a guide cannot say what the database does not
//! do. Each page of `docs/guide/timeseries` has a database of its own. Every statement in a
//! block of `sql` must work, and every one in a block of `sql error` must be refused.

use std::path::Path;

use super::*;

/// Returns the statements of a block, without comments.
fn statements(block: &str) -> Vec<String> {
    let lines = block.lines().filter(|line| !line.trim().starts_with("--"));
    let text = lines.collect::<Vec<_>>().join("\n");
    let statements = text.split(';').map(str::trim);
    statements
        .filter(|each| !each.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_examples_of_the_time_series_guides_run() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/guide/timeseries");
    let mut pages: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "md"))
        .collect();
    pages.sort();
    assert!(pages.len() >= 7, "{pages:?}");
    let mut count = 0;
    for page in pages {
        let name = page.file_name().unwrap().to_string_lossy().into_owned();
        let db: Db = Database::new(MemoryStore::new());
        // Whether the block that a line is in must fail, if it is in one.
        let mut fails = None;
        let mut block = String::new();
        for line in std::fs::read_to_string(&page).unwrap().lines() {
            match (fails, line.trim()) {
                (None, "```sql") => fails = Some(false),
                (None, "```sql error") => fails = Some(true),
                (Some(fails_now), "```") => {
                    for statement in statements(&block) {
                        let result = run(&db, &statement);
                        count += 1;
                        match (fails_now, result) {
                            (false, Err(error)) => panic!("{name}: {error}\n{statement}"),
                            (true, Ok(_)) => panic!("{name}: this works\n{statement}"),
                            _ => {}
                        }
                    }
                    block.clear();
                    fails = None;
                }
                (Some(_), _) => block += &format!("{line}\n"),
                (None, _) => {}
            }
        }
        assert!(fails.is_none(), "{name}: a block does not end");
    }
    assert!(count > 80, "{count}");
}
