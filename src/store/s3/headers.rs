//! Reads the headers of many segments. One request takes a few hundred milliseconds over the
//! internet, and there can be a hundred headers after a checkpoint, so it makes several
//! requests at the same time.

use std::{collections::VecDeque, future::poll_fn, ops::RangeInclusive, pin::Pin, task::Poll};

use super::{segment::SegmentHeader, segment_key};
use crate::store::{Error, ObjectStore, PAGE_SIZE, Result};

/// Most requests at the same time.
pub const AT_ONCE: usize = 16;

/// The header of a segment and its length, or `None` if there is no such segment.
type Header = Result<Option<(SegmentHeader, usize)>>;

enum Reading<'a> {
    Waiting(Pin<Box<dyn Future<Output = Header> + Send + 'a>>),
    Done(Header),
}

/// Returns the headers in the order of the segments, and reads ahead.
pub struct Headers<'a, O> {
    objects: &'a O,
    /// Those that no request was made for yet.
    rest: RangeInclusive<u64>,
    /// The oldest is at the front.
    reading: VecDeque<Reading<'a>>,
}

impl<'a, O: ObjectStore> Headers<'a, O> {
    pub fn new(objects: &'a O, sequences: RangeInclusive<u64>) -> Self {
        Self {
            objects,
            rest: sequences,
            reading: VecDeque::new(),
        }
    }

    /// Returns `None` after the last one.
    pub async fn next(&mut self) -> Option<Header> {
        while self.reading.len() < AT_ONCE
            && let Some(sequence) = self.rest.next()
        {
            let read = Box::pin(read_header(self.objects, sequence));
            self.reading.push_back(Reading::Waiting(read));
        }
        if self.reading.is_empty() {
            return None;
        }
        poll_fn(|context| {
            for each in &mut self.reading {
                if let Reading::Waiting(read) = each
                    && let Poll::Ready(header) = read.as_mut().poll(context)
                {
                    *each = Reading::Done(header);
                }
            }
            match self.reading.pop_front() {
                Some(Reading::Done(header)) => Poll::Ready(Some(header)),
                Some(waiting) => {
                    self.reading.push_front(waiting);
                    Poll::Pending
                }
                None => Poll::Ready(None),
            }
        })
        .await
    }
}

/// Reads the header of one segment.
pub async fn read_header(objects: &impl ObjectStore, sequence: u64) -> Header {
    let key = segment_key(sequence);
    let Some(start) = objects.get_range(&key, 0, PAGE_SIZE as u64).await? else {
        return Ok(None);
    };
    let length = SegmentHeader::length(&start)?;
    let bytes = if length <= start.len() {
        start
    } else {
        let bytes = objects.get_range(&key, 0, length as u64).await?;
        bytes.ok_or(Error::CorruptObject("a segment went missing"))?
    };
    let header = SegmentHeader::decode(&bytes)?;
    if header.sequence != sequence {
        return Err(Error::CorruptObject("a segment has the wrong name"));
    }
    Ok(Some((header, length)))
}
