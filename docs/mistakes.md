# Mistakes

Tests that pass prove little if they cannot fail. So we break the code on purpose, one
mistake at a time, and see which tests notice.

`mistakes/run.py` makes this page from [the list](../mistakes/list.toml). Do not change it
by hand. It takes a while, and does not run by itself.

50 of 52 are noticed.

## The local log

| Mistake | Noticed by |
|---|---|
| A commit is written, but not synced | `opening_that_failed_leaves_nothing_that_only_looks_clean`, `what_the_log_confirmed_survives_any_failure`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory`, `every_request_goes_wrong_once_with_a_local_log` |
| A new file is not synced | `what_the_log_confirmed_survives_any_failure` |
| The name of a new file is not synced | `opening_that_failed_leaves_nothing_that_only_looks_clean`, `what_the_log_confirmed_survives_any_failure`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory`, `every_request_goes_wrong_once_with_a_local_log` |
| The directory of a new database is not synced into the one above it | `opening_that_failed_leaves_nothing_that_only_looks_clean`, `what_the_log_confirmed_survives_any_failure`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory`, `every_request_goes_wrong_once_with_a_local_log` |
| Opening trusts what it can read, and does not write it again | `what_the_log_confirmed_survives_any_failure`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory`, `every_request_goes_wrong_once_with_a_local_log` |
| Opening trusts zeros after the last record, although their sync may have failed | `opening_that_failed_leaves_nothing_that_only_looks_clean` |
| Half a record stays before the next file | `what_the_log_confirmed_survives_any_failure`, `every_request_goes_wrong_once_with_a_local_log` |
| Commits go on after one whose write failed | `a_failed_write_to_the_log_is_unknown_and_stops_changes` |
| A log is used although another server has written since | `every_request_goes_wrong_once_with_a_local_log`, `simulate_s3_with_random_faults`, `simulate_s3_with_seeds_that_failed`, `a_log_is_set_aside_if_another_machine_wrote_after_it` |
| A log whose changes are lost is not set aside | `simulate_s3_with_random_faults`, `simulate_s3_with_seeds_that_failed`, `a_log_is_set_aside_if_another_machine_wrote_after_it` |
| After a restart, new pages get IDs that the log has already | `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, `simulate_sql`, and 7 more |
| The log is deleted although its upload failed | `a_seed_always_gives_the_same_run`, `simulate_queue`, `simulate_sql`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory`, and 6 more |

## Segments and servers that take over

| Mistake | Noticed by |
|---|---|
| The segment of another server is taken for our own | `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, `simulate_sql`, and 6 more |
| Opening does not write a segment, so the old server can go on | `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, `simulate_sql`, and 11 more |
| After a long time, a write does not look for the checkpoint of a new server | `simulate_s3_with_random_faults`, `simulate_s3_with_seeds_that_failed`, `a_writer_back_from_a_long_pause_cannot_write_where_reclaim_deleted` |
| A commit without an answer is reported as not saved | `others_do_not_try_again_when_the_store_does_not_know`, `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, and 8 more |
| A segment without an answer is not sent again | `others_do_not_try_again_when_the_store_does_not_know`, `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, and 10 more |
| Opening does not notice that a segment in the middle is missing | **Nothing.** Harmless: reading the segments finds the same hole. |
| A flush leaves out pages that a new branch still has | `every_operation_of_the_disk_goes_wrong_once_in_a_directory`, `every_request_goes_wrong_once_with_a_local_log`, `simulate_s3_with_random_faults`, `simulate_s3_with_seeds_that_failed`, and 4 more |
| After a restart, a flush leaves out pages that the segment before it needs | **Nothing.** Harmless, as far as we know: no branch has those pages any more, and the log still does. |

## GC and compaction

| Mistake | Noticed by |
|---|---|
| GC only keeps what the log needs, not the older state in S3 | `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, `simulate_sql`, and 7 more |
| GC does not know what a flush has just taken | `gc_keeps_what_a_flush_has_just_taken` |
| GC does not keep what a segment without an answer has | `every_request_goes_wrong_once_without_a_log`, `gc_keeps_what_a_restore_that_may_not_have_arrived_needs` |
| GC deletes what was committed while it ran | `gc_frees_exactly_the_unreachable_pages`, `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, and 3 more |
| GC deletes what an open transaction still reads | `cursor_keeps_its_pages_without_its_snapshot`, `deleted_branch_is_freed_once_nothing_uses_it`, `gc_frees_exactly_the_unreachable_pages`, `garbage_is_collected_by_itself`, and 10 more |
| GC deletes what a restore is about to use | `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, `simulate_sql`, and 1 more |
| Compaction also saves pages that GC forgot meanwhile | `compaction_does_not_bring_back_what_gc_forgot_before_it_had_the_turn` |
| GC says that a page died before a checkpoint that still has it | `simulate_s3_with_random_faults` |

## Reclaim

| Mistake | Noticed by |
|---|---|
| Segments are deleted although no checkpoint is newer than their death | `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, `simulate_sql`, and 20 more |
| Segments are deleted at once, and not after the retention | `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, `simulate_sql`, and 26 more |
| All checkpoints but the newest are deleted | `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, `simulate_sql`, and 8 more |
| Segments are deleted before the checkpoints that need them | `every_operation_of_the_disk_goes_wrong_once_in_a_directory`, `a_reclaim_that_stops_halfway_leaves_no_checkpoint_without_its_segments` |
| Logs within the retention are deleted | `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, `simulate_sql`, and 10 more |
| A checkpoint counts although it was not saved | `a_seed_always_gives_the_same_run`, `simulate_queue`, `simulate_sql`, `every_request_goes_wrong_once_without_a_log`, and 2 more |

## Restore

| Mistake | Noticed by |
|---|---|
| A restore does not flush first | `a_seed_always_gives_the_same_run`, `simulate_meter`, `simulate_queue`, `simulate_sql`, and 9 more |
| A restore goes on although the newest log could not be uploaded | `a_restore_is_exact_or_fails_if_the_log_cannot_be_uploaded` |
| Reclaim can delete what a restore is reading | `a_reclaim_during_a_restore_deletes_nothing_that_it_needs` |
| A restore gives older data if a log is gone, without an error | `every_operation_of_the_disk_goes_wrong_once_in_a_directory`, `every_request_goes_wrong_once_with_a_local_log`, `a_reclaim_during_a_restore_deletes_nothing_that_it_needs`, `a_restore_with_a_longer_retention_says_that_the_log_is_deleted` |
| A restore to the exact time of a segment that opening wrote gives older data | `every_operation_of_the_disk_goes_wrong_once_in_a_directory`, `every_request_goes_wrong_once_with_a_local_log` |
| A server that was replaced reads the log of the new one | `a_restore_does_not_read_the_log_of_a_server_that_took_over` |
| Open transactions do not notice that main went back | `simulate_s3_with_random_faults`, `a_restore_of_the_same_branch_can_keep_what_it_was_and_be_undone` |
| Pages that a restore brings back are not saved in a segment | `simulate_meter`, `simulate_queue`, `simulate_sql`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory`, and 9 more |

## Objects in a directory

| Mistake | Noticed by |
|---|---|
| An object gets its name before its content is synced | `a_directory_that_a_crash_left_is_not_trusted`, `a_new_directory_whose_sync_failed_is_not_trusted`, `an_object_that_was_confirmed_survives_any_failure`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory` |
| The name of an object is not synced | `a_directory_that_a_crash_left_is_not_trusted`, `a_new_directory_whose_sync_failed_is_not_trusted`, `an_object_that_was_confirmed_survives_any_failure`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory` |
| An object keeps its name although the sync of the name failed | `an_object_that_was_confirmed_survives_any_failure` |
| A file becomes an object before its new length is synced | `an_object_that_was_confirmed_survives_any_failure`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory` |
| The name of a new directory is not synced | `a_new_directory_whose_sync_failed_is_not_trusted`, `an_object_that_was_confirmed_survives_any_failure`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory` |
| A new directory stays although the sync of its name failed | `a_new_directory_whose_sync_failed_is_not_trusted` |
| Opening trusts the names that it can read, and does not sync the directories | `an_object_that_was_confirmed_survives_any_failure` |
| Opening does not sync the name of the directory itself | `a_directory_that_a_crash_left_is_not_trusted` |
| A delete is not synced | `an_object_that_was_confirmed_survives_any_failure`, `every_operation_of_the_disk_goes_wrong_once_in_a_directory` |
| Opening leaves the temporary files of a crash | `deletes_what_a_crash_left` |
