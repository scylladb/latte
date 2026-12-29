use futures::stream::{Fuse, Skip};
use futures::{Stream, StreamExt};
use pin_project::pin_project;
use std::cmp;
use std::fmt::Debug;
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use tokio::time::interval;
use tokio::time::{Duration, Instant, MissedTickBehavior};
use tokio_stream::wrappers::IntervalStream;

pub trait ChunksExt: Stream {
    /// Splits the stream into chunks delimited by time or by number of items.
    ///
    /// When polled, it collects the items from the original stream into the current chunk
    /// until the desired number of items is collected or until the period of time passes.
    /// Then it emits the chunk and sets a new one as the current one and the cycle repeats.
    /// Can emit an empty chunk if no items from the original stream were ready before the
    /// period of time elapses.
    ///
    /// # Parameters
    /// - `count`: maximum number of items added to a chunk
    /// - `period`: maximum amount of time a chunk can be kept before releasing it
    /// - `new_chunk`: a function to create an empty chunk
    /// - `accumulate`: a function to add original stream items to the current chunk
    fn chunks_aggregated<Chunk, NewChunkFn, AccumulateFn>(
        self,
        count: u64,
        period: Duration,
        new_chunk: NewChunkFn,
        accumulate: AccumulateFn,
    ) -> ChunksAggregated<Self, Chunk, NewChunkFn, AccumulateFn>
    where
        Self: Sized,
        NewChunkFn: Fn() -> Chunk,
        AccumulateFn: Fn(&mut Chunk, Self::Item),
    {
        ChunksAggregated::new(self, count, period, new_chunk, accumulate)
    }
}

impl<S: Stream> ChunksExt for S {}

#[pin_project]
pub struct ChunksAggregated<Src, Chunk, NewChunkFn, AddFn> {
    #[pin]
    src: Fuse<Src>,
    new_chunk: NewChunkFn,
    accumulate: AddFn,
    max_chunk_size: u64,
    #[pin]
    clock: Clock,
    /// When the source stops starting new items; taken once the tick following it is skipped
    deadline: Option<Instant>,
    current_chunk: Option<Chunk>,
    current_chunk_size: u64,
}

#[pin_project(project = ClockProj)]
enum Clock {
    Some(#[pin] Skip<IntervalStream>),
    None,
}

impl<Src, Item, Chunk, NewChunkFn, AccumulateFn>
    ChunksAggregated<Src, Chunk, NewChunkFn, AccumulateFn>
where
    Src: Stream<Item = Item>,
    NewChunkFn: Fn() -> Chunk,
    AccumulateFn: Fn(&mut Chunk, Item),
{
    pub fn new(
        src: Src,
        max_chunk_size: u64,
        period: Duration,
        new_chunk: NewChunkFn,
        accumulate: AccumulateFn,
    ) -> Self {
        let clock = if period < Duration::MAX {
            let mut interval = interval(period);
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
            Clock::Some(IntervalStream::new(interval).skip(1))
        } else {
            Clock::None
        };

        let current_chunk = Some(new_chunk());

        Self {
            new_chunk,
            accumulate,
            src: src.fuse(),
            max_chunk_size,
            clock,
            deadline: None,
            current_chunk,
            current_chunk_size: 0,
        }
    }

    /// Sets the time when the source stops starting new items and only finishes the pending ones.
    ///
    /// The first period ending at or after the deadline doesn't end its chunk.
    /// Otherwise, the few items finished after it would make a tiny last chunk,
    /// with statistics not comparable to the full ones.
    /// Only one period end is skipped, so a source finishing slowly still emits chunks.
    pub fn with_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    fn next_chunk(self: Pin<&mut Self>) -> Option<Chunk> {
        let this = self.project();
        *this.current_chunk_size = 0;
        this.current_chunk.replace((this.new_chunk)())
    }

    fn final_chunk(self: Pin<&mut Self>) -> Option<Chunk> {
        let this = self.project();
        *this.current_chunk_size = 0;
        this.current_chunk.take()
    }
}

/// Waits for the end of the current period, skipping the first one that ends after the deadline.
fn poll_period_end(
    mut clock: Pin<&mut Clock>,
    deadline: &mut Option<Instant>,
    cx: &mut Context<'_>,
) -> Poll<()> {
    loop {
        let tick = match clock.as_mut().project() {
            ClockProj::Some(clock) => ready!(clock.poll_next(cx)),
            ClockProj::None => return Poll::Pending,
        };
        // NOTE: after skipping a tick, poll the clock again, so it wakes this task up on the next one
        if deadline
            .take_if(|deadline| tick.is_some_and(|tick| tick >= *deadline))
            .is_none()
        {
            return Poll::Ready(());
        }
    }
}

impl<Src, Item, Chunk, NewChunkFn, AddFn> Stream for ChunksAggregated<Src, Chunk, NewChunkFn, AddFn>
where
    Item: Debug,
    Src: Stream<Item = Item>,
    NewChunkFn: Fn() -> Chunk,
    AddFn: Fn(&mut Chunk, Item),
{
    type Item = Chunk;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.as_mut().project();

        // The number of items we attempt to get from the underlying stream in this poll.
        // This must be limited, because it is possible that the underlying
        // stream is always ready, and we must eventually yield back to the executor.
        let mut remaining_count = cmp::min(128, *this.max_chunk_size - *this.current_chunk_size);

        // Add ready items in the source stream to the current chunk:
        while remaining_count > 0 {
            match this.src.as_mut().poll_next(cx) {
                // Add a ready item in the source stream to the current chunk:
                Poll::Ready(Some(item)) => {
                    *this.current_chunk_size += 1;
                    remaining_count -= 1;
                    let chunk = this.current_chunk.as_mut().expect("chunk must be set");
                    (this.accumulate)(chunk, item);
                }
                // End of stream, emit the last batch.
                // Subsequent calls will emit Poll::Ready(None)
                Poll::Ready(None) => {
                    return Poll::Ready(self.final_chunk());
                }
                // No more items in source
                Poll::Pending => {
                    // Don't return yet, we need to check the clock,
                    // because maybe we need to emit the batch
                    break;
                }
            }
        }

        // Check the clock, if installed
        let period_ended = poll_period_end(this.clock.as_mut(), this.deadline, cx).is_ready();

        // Either the time limit reached or the item count limit reached - switch to the next batch
        if period_ended || this.current_chunk_size >= this.max_chunk_size {
            return Poll::Ready(self.next_chunk());
        }

        // If we fetched all the items we requested that means the underlying stream has likely
        // more ready items waiting for us, so mark this task as ready, so we get polled again ASAP:
        if remaining_count == 0 {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod test {
    use crate::exec::chunks::{ChunksAggregated, ChunksExt};
    use futures::{stream, FutureExt, StreamExt};
    use std::time::Duration;
    use tokio::time::{interval, sleep_until, Instant};
    use tokio_stream::wrappers::IntervalStream;

    /// Emits an item at each of the given times in milliseconds, then ends.
    fn items_at(times_ms: &'static [u64]) -> impl futures::Stream<Item = u64> + Unpin {
        let start = Instant::now();
        Box::pin(stream::iter(times_ms).then(move |&t| async move {
            sleep_until(start + Duration::from_millis(t)).await;
            t
        }))
    }

    #[tokio::test]
    async fn test_empty() {
        let s = stream::empty::<u64>();
        let batched = ChunksAggregated::new(s, 2, Duration::from_secs(100), Vec::new, Vec::push);
        let results: Vec<_> = batched.collect().await;
        assert_eq!(results, vec![vec![0; 0]]);
    }

    #[tokio::test]
    async fn test_count() {
        let s = stream::iter(vec![1, 2, 3, 4, 5]);
        let batched = ChunksAggregated::new(s, 2, Duration::from_secs(100), Vec::new, Vec::push);
        let results: Vec<_> = batched.collect().await;
        assert_eq!(results, vec![vec![1, 2], vec![3, 4], vec![5]]);
    }

    #[tokio::test]
    async fn test_period() {
        tokio::time::pause();

        let s = IntervalStream::new(interval(Duration::from_secs(1)))
            .enumerate()
            .map(|x| x.0)
            .skip(1)
            .take(5);
        let mut batched =
            s.chunks_aggregated(u64::MAX, Duration::from_secs(2), Vec::new, Vec::push);
        assert!(batched.next().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(batched.next().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(batched.next().await, Some(vec![1, 2]));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(batched.next().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(batched.next().await, Some(vec![3, 4]));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(batched.next().await, Some(vec![5]));
    }

    #[tokio::test(start_paused = true)]
    async fn test_items_finished_after_deadline_join_last_chunk() {
        // The deadline passes just before the 2nd period ends, like in a benchmark
        // which starts its clock before starting the workers.
        let deadline = Instant::now() + Duration::from_millis(1999);
        let results: Vec<_> = items_at(&[500, 1500, 1990, 2003])
            .chunks_aggregated(u64::MAX, Duration::from_secs(1), Vec::new, Vec::push)
            .with_deadline(Some(deadline))
            .collect()
            .await;
        assert_eq!(results, vec![vec![500], vec![1500, 1990, 2003]]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_only_one_period_end_is_skipped_after_deadline() {
        let deadline = Instant::now() + Duration::from_millis(1999);
        let results: Vec<_> = items_at(&[500, 1500, 2500, 3500, 4500])
            .chunks_aggregated(u64::MAX, Duration::from_secs(1), Vec::new, Vec::push)
            .with_deadline(Some(deadline))
            .collect()
            .await;
        assert_eq!(
            results,
            vec![vec![500], vec![1500, 2500], vec![3500], vec![4500]]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_deadline_inside_period_keeps_chunks() {
        let deadline = Instant::now() + Duration::from_millis(2500);
        let results: Vec<_> = items_at(&[500, 1500, 2400, 2510])
            .chunks_aggregated(u64::MAX, Duration::from_secs(1), Vec::new, Vec::push)
            .with_deadline(Some(deadline))
            .collect()
            .await;
        assert_eq!(results, vec![vec![500], vec![1500], vec![2400, 2510]]);
    }
}
