# Pages of a commit that failed

Not a bug we had, but one that is easy to add. Our first simulation did not notice it.

> The store of one file (`src/store/file.rs`) was removed in December 2026, with the tests named
> below. The rule still holds for every store.

## The trap

A commit fails, so it seems right to give its pages back for others to use. That is only safe
**before its slot is written**.

## Why

Writing the slot can report an error although the slot reached the disk. After a crash, that commit
may then be found as the newest. If another commit has used its pages in the meantime, the
tree is damaged.

## The rule

| The commit failed | Its pages |
|---|---|
| Before writing the slot, for example because the disk is full | Give them back, or a full disk loses more space with every attempt |
| While writing the slot, or later | Keep them reserved until the file is opened again |

For the same reason, a commit that returned an I/O error may still turn up after the file is opened
again. No database can avoid that, because the disk did not tell us what happened.

## Guarded by

`pages_of_a_failed_slot_are_not_used_again` and `full_disk_loses_no_space`.

The random simulation only found this once a failed write could arrive completely, and then only in
the long run. **A simulation only finds the failures that its disk can have.**
