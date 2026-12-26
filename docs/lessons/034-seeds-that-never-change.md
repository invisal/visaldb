# Seeds that never change

Found in December 2026, in the first minute in which the property tests ran with new seeds.

## What went wrong

A restore returns `last_change`, the time of the newest change that the restored state has. It said
that this was at step 4, but nothing had changed since the database was created.

**Impact:** Minor: only the time that was shown was wrong. The restored data was right. It could
happen to anyone who restored to a time after the database was opened, and before the next change.

## Why

Opening writes a segment, although it changes nothing. If a checkpoint is written with it, a restore
that begins there took the time of that segment for the time of the last change. The checkpoint
did not say when the branches last changed, and an older segment that would may be deleted. Now it
says so, since version 3 of its format.

`a_restore_gives_exactly_what_there_was_at_any_time` checks this time, and passed on every push. But
it always ran the same 40 seeds, and none of them opens the database twice before the first change
and then restores. New seeds needed about 1,600 runs to find it.

## The rule

**A random test with a fixed seed only looks where it has looked before.** It guards against new
mistakes, but does not find old ones. So a property test needs both: fixed seeds on each push, and
new ones every night.

## Guarded by

`opening_is_not_a_change_that_a_restore_finds`, and the seed that found it, which
`a_restore_gives_exactly_what_there_was_at_any_time` now always runs. For the rule, the tests that
end in `_with_new_seeds`, in `.github/workflows/nightly.yml`.
