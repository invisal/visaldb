# Lessons

Traps that we fell into, or nearly did. Each note says what went wrong, why, which rule
follows from it, and which test guards it.

**Read the notes on storage before you change `src/store/dir.rs` or `src/store/s3/`.** Some
steps there look unnecessary, and the damage only shows after a disk error, a lost answer or a
crash. Some notes are about the store of one file, which was removed in December 2026; their rules
still hold.

| Note | Rule in one line |
|---|---|
| [A sync after a failed sync proves nothing](failed-sync.md) | Write it again before you sync it again |
| [A crash while a file is created](unfinished-file.md) | Every step can be the last one, also the first |
| [A rejected commit can come back](rejected-commit-comes-back.md) | What does not count has to be removed, not only skipped |
| [Pages of a commit that failed](pages-of-a-failed-commit.md) | "Failed" can still mean that it is on the disk |
| [Trying again what may be saved already](saved-twice.md) | Only try again what is certainly not saved |
| [Knowing our own segment by its bytes](same-bytes.md) | What tells it is ours must be something only we could write |
| [A deleted object frees its name](deleted-name.md) | A fence made of names stops working where names are deleted |
| [GC for the copy that survives](gc-for-the-copy-that-survives.md) | Keep what every copy that can come back needs |
| [Dead but needed](dead-but-needed.md) | Data can be garbage while what is next to it is not |
| [GC forgot what only the history needs](history-between-segments.md) | When more of the past can be reached, look again at everything that deletes |
| [Two looks at a moving end](two-looks-at-a-moving-end.md) | What two requests say can differ because time passed |
| [A test that only proved itself](test-that-proves-itself.md) | Check for damage, not for our own rule |
| [A test that did almost nothing](test-that-does-nothing.md) | Count what a random test really does |
| [The parser can drop words without an error](parser-drops-words.md) | Try each optional part: it must work or be refused |
| [A new kind of value in keys](two-ways-through-a-key.md) | The compiler does not find places that know a kind by its byte |
| [A function that was called while planning](called-while-planning.md) | A function that does something is not folded |
| [A function in an index can never change](functions-in-indexes.md) | What is in a key must be the same when we calculate it again |
| [A benchmark that ran in memory](benchmark-in-memory.md) | Both sides of a comparison must write to the same disk |
| [A step chosen before the change that settled](settled-before-the-step.md) | When a simulation fails, find out first whether the store or the model is wrong |
| [A wake that was left over](a-wake-left-over.md) | Parking is shared by everything on the thread, `block_on` too |
| [A part of a statement that is written and read again](text-read-twice.md) | What the parser returned is never written as text to be read again |
| [Leftovers known by their name](leftovers-by-name.md) | Delete only what you can prove is not in use, and the proof must come first |
| [The first line of the output](first-line-of-output.md) | Nothing after `listening on` may fail |
| [A seed that ran two ways](a-seed-that-ran-two-ways.md) | What a seeded test depends on must not come in the order of a `HashMap` |
| [A tool that opened the database without its log](a-tool-without-the-log.md) | Every program that opens a database must use the same log |
| [A sync that also saves the size](a-sync-that-saves-the-size.md) | A file that is synced on every write should not grow on every write |
| [The status of a failed transaction](status-of-a-failed-transaction.md) | Know who keeps a state, and change it before they read it |
| [A tool that fails without a word](a-tool-that-fails-without-a-word.md) | Get the tool's own error before you guess |
| [An operator that stands in for another](a-stand-in-operator.md) | Test the property it was chosen for at both of its edges |
| [A new field at the end is not safe for older versions](fields-at-the-end.md) | What a program does not know, it must refuse or keep |
| [Kumo's base size is only a token](kumo-base-size.md) | Tokens size what uses them: set the base size on `body` yourself |

## Adding a note

Add one when a bug surprised us, when a fix looks unnecessary, or when we believed something
that was wrong. Use the same headings, keep it under a page, and add it to the table.
