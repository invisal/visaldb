//! Moves the recent rows of time series into blocks, after a commit that added rows to them.
//! See `docs/internals/05-timeseries.md`.
//!
//! There is no job and no schedule. A table that gets no rows needs no sealing.

use std::sync::atomic::Ordering;

use crate::{
    Database, Result,
    database::{ResetOnDrop, Writer},
    relational::{self, blocks, encode_key, prefix_range},
    store::PageStore,
};

impl<S: PageStore> Database<S> {
    /// Commits what statements did. If they added rows to time series, this then seals those
    /// that have enough recent rows.
    pub(crate) async fn commit_sql(&self, branch: &str, mut txn: Writer<'_, S>) -> Result<()> {
        let series = txn.take_series();
        txn.commit().await?;
        for table in &series {
            // The changes are saved, so an error here must not look like a failed commit.
            // The rows stay where they are, and the next commit tries again.
            let _ = self.seal(branch, table).await;
        }
        Ok(())
    }

    /// Moves recent rows of a time series into blocks, as long as it has enough of them.
    /// Returns how many seals that were. What a query returns does not change.
    ///
    /// This happens by itself after a commit. Does nothing if a seal is running already.
    pub async fn seal(&self, branch: &str, table: &str) -> Result<usize> {
        if self.sealing.running.swap(true, Ordering::Acquire) {
            return Ok(0);
        }
        let _running = ResetOnDrop(&self.sealing.running);
        let mut seals = 0;
        while self.seal_once(branch, table).await? {
            seals += 1;
        }
        // New blocks are the moment to look for old ones: a table that gets no rows is not
        // looked at, and its old rows are left out by who reads them.
        if seals > 0 {
            self.delete_old_blocks(branch, table).await?;
        }
        Ok(seals)
    }

    /// Deletes the blocks of a time series whose rows are all older than it keeps them.
    /// Returns how many seals that were. What a query returns does not change, as such rows
    /// are left out when they are read.
    ///
    /// This happens by itself after a seal. Does nothing if a seal is running.
    pub async fn delete_old(&self, branch: &str, table: &str) -> Result<usize> {
        if self.sealing.running.swap(true, Ordering::Acquire) {
            return Ok(0);
        }
        let _running = ResetOnDrop(&self.sealing.running);
        self.delete_old_blocks(branch, table).await
    }

    async fn delete_old_blocks(&self, branch: &str, name: &str) -> Result<usize> {
        let mut all = 0;
        // Each round deletes seals, so there are no more rounds than seals. Without this, a
        // mistake that deletes nothing would go on forever, and no seal could run again.
        let mut rounds_left = usize::MAX;
        loop {
            let mut txn = self.write(branch).await?;
            let table = relational::find_table(&*txn, name).await?;
            let series = table.series.as_ref();
            // The time of this transaction: nobody who begins later can want these rows.
            let cutoff = series.and_then(|series| series.cutoff(txn.started().into()));
            let Some(cutoff) = cutoff else {
                return Ok(all);
            };
            if rounds_left == usize::MAX {
                rounds_left = blocks::seals(&*txn, &table).await?.len() / blocks::MAX_SEALS_DELETED;
            }
            let deleted = blocks::delete_old(&mut txn, &table, cutoff).await?;
            if deleted == 0 {
                return Ok(all);
            }
            txn.commit().await?;
            all += deleted;
            if deleted < blocks::MAX_SEALS_DELETED || rounds_left == 0 {
                return Ok(all);
            }
            rounds_left -= 1;
        }
    }

    /// Returns whether it moved rows.
    async fn seal_once(&self, branch: &str, name: &str) -> Result<bool> {
        let needed = self.sealing.rows as u64;
        {
            // Most often there is nothing to do, and this says so without a transaction.
            let snapshot = self.read(branch).await?;
            let table = relational::find_table(&snapshot, name).await?;
            let recent = prefix_range(encode_key(table.id, &[]));
            if table.series.is_none() || snapshot.estimate(&recent).await? < needed {
                return Ok(false);
            }
        }
        let mut txn = self.write(branch).await?;
        // Read again: this is what makes a change of the table a conflict.
        let table = relational::find_table(&*txn, name).await?;
        if table.series.is_none() {
            return Ok(false);
        }
        let (rows, block_rows) = (self.sealing.rows, self.sealing.block_rows);
        let moved = blocks::seal(&mut txn, &table, rows, block_rows).await?;
        // Fewer than a whole seal: others have sealed since the look above.
        if moved < rows {
            return Ok(false);
        }
        txn.commit().await?;
        Ok(true)
    }
}
