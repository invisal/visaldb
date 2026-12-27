//! Moves the recent rows of time series into blocks, after a commit that added rows to them.
//! See `docs/timeseries/seal.md`.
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
        Ok(seals)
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
