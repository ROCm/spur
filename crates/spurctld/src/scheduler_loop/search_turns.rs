// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use spur_core::job::{Job, JobId};

/// Jobs an earlier pass ran out of time before searching for. A pass always starts at the
/// queue front, so without this the jobs behind a costly front would never search.
#[derive(Debug, Default)]
pub(crate) struct SearchTurns {
    missed: Vec<JobId>,
    /// Jobs whose eviction was called off once. The next one goes ahead, or a job that
    /// keeps losing the freed nodes to others would never evict.
    called_off: HashSet<JobId>,
}

/// Turns a pass gives whatever they take: one for the queue front, one for a missed job
/// if there is one. With fewer, a slow controller would never get past the front.
const LEAST_TURNS: usize = 2;

impl SearchTurns {
    /// Starts a pass that gives no new turn once `limit` has gone by.
    pub(super) fn start<'t, 'j>(
        &'t mut self,
        queue: &[&'j Job],
        limit: Duration,
    ) -> PassTurns<'t, 'j> {
        let earlier = std::mem::take(&mut self.missed);
        let mut missed = Vec::new();
        if !earlier.is_empty() || !self.called_off.is_empty() {
            let position: HashMap<_, _> =
                queue.iter().zip(0..).map(|(j, i)| (j.job_id, i)).collect();
            missed.extend(earlier.iter().filter_map(|id| position.get(id).copied()));
            self.called_off.retain(|id| position.contains_key(id));
        }
        PassTurns {
            turns: self,
            queue: queue.to_vec(),
            missed,
            served: vec![false; queue.len()],
            queue_at: 0,
            missed_at: 0,
            missed_is_next: false,
            started: Instant::now(),
            limit,
            turns_given: 0,
            stopped: false,
            called_off: Vec::new(),
        }
    }
}

/// One pass over the queue, alternating between its front and the jobs missed earlier.
/// Dropping it, on whichever path the pass ends, keeps the jobs still missed.
pub(super) struct PassTurns<'t, 'j> {
    turns: &'t mut SearchTurns,
    queue: Vec<&'j Job>,
    /// Queue positions, in the order they were missed.
    missed: Vec<usize>,
    served: Vec<bool>,
    queue_at: usize,
    missed_at: usize,
    missed_is_next: bool,
    started: Instant,
    limit: Duration,
    turns_given: usize,
    stopped: bool,
    called_off: Vec<JobId>,
}

impl<'j> PassTurns<'_, 'j> {
    /// The next job whose turn it is, among those `wants_turn` accepts. The others are
    /// done for this pass without using up a turn. `None` ends the pass.
    pub(super) fn next(&mut self, wants_turn: impl Fn(&Job) -> bool) -> Option<&'j Job> {
        while let Some(at) = self.peek() {
            if !wants_turn(self.queue[at]) {
                self.served[at] = true;
                continue;
            }
            // Checked between turns only, so a search that started always finishes.
            if self.turns_given >= LEAST_TURNS && self.started.elapsed() >= self.limit {
                self.stopped = true;
                return None;
            }
            self.served[at] = true;
            self.turns_given += 1;
            self.missed_is_next = !self.missed_is_next;
            return Some(self.queue[at]);
        }
        None
    }

    fn peek(&mut self) -> Option<usize> {
        while self
            .missed
            .get(self.missed_at)
            .is_some_and(|&i| self.served[i])
        {
            self.missed_at += 1;
        }
        while self.served.get(self.queue_at) == Some(&true) {
            self.queue_at += 1;
        }
        let missed = self.missed.get(self.missed_at).copied();
        let front = (self.queue_at < self.queue.len()).then_some(self.queue_at);
        if self.missed_is_next {
            missed.or(front)
        } else {
            front
        }
    }

    /// Records that `job`'s eviction was called off, and gives it an early turn next pass.
    pub(super) fn call_off(&mut self, job: JobId) {
        self.turns.called_off.insert(job);
        self.called_off.push(job);
    }

    /// Whether `job`'s eviction was called off before; asking forgets it.
    pub(super) fn was_called_off(&mut self, job: JobId) -> bool {
        self.turns.called_off.remove(&job)
    }

    /// How many jobs the pass did not get to, if it ran out of time. Some of them may
    /// not want a turn.
    pub(super) fn out_of_time(&self) -> Option<usize> {
        self.stopped
            .then(|| self.served.iter().filter(|served| !**served).count())
    }

    pub(super) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn still_missed(&self) -> Vec<JobId> {
        let waiting = |order: &mut dyn Iterator<Item = usize>| -> Vec<JobId> {
            order
                .filter(|&i| !self.served[i])
                .map(|i| self.queue[i].job_id)
                .collect()
        };
        let missed = waiting(&mut self.missed.iter().copied());
        if missed.is_empty() && self.stopped {
            return waiting(&mut (0..self.queue.len()));
        }
        missed
    }
}

impl Drop for PassTurns<'_, '_> {
    fn drop(&mut self) {
        let mut missed = std::mem::take(&mut self.called_off);
        missed.extend(self.still_missed());
        self.turns.missed = missed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spur_core::job::JobSpec;

    fn jobs(ids: impl IntoIterator<Item = JobId>) -> Vec<Job> {
        ids.into_iter()
            .map(|id| Job::new(id, JobSpec::default()))
            .collect()
    }

    /// The order in which a pass serves `queue`. Without `enough_time` it gives two turns.
    fn pass(turns: &mut SearchTurns, queue: &[Job], enough_time: bool) -> Vec<JobId> {
        let queue: Vec<_> = queue.iter().collect();
        let limit = if enough_time {
            Duration::MAX
        } else {
            Duration::ZERO
        };
        let mut pass = turns.start(&queue, limit);
        std::iter::from_fn(|| pass.next(|_| true).map(|job| job.job_id)).collect()
    }

    #[test]
    fn a_called_off_job_is_asked_once_and_gets_an_early_turn() {
        let mut turns = SearchTurns::default();
        let queue = jobs(1..=4);
        let waiting: Vec<_> = queue.iter().collect();
        let mut first = turns.start(&waiting, Duration::MAX);
        assert!(!first.was_called_off(3));
        first.call_off(3);
        drop(first);
        assert_eq!(pass(&mut turns, &queue, false), [1, 3]);
        let mut later = turns.start(&waiting, Duration::MAX);
        assert!(later.was_called_off(3) && !later.was_called_off(3));
    }

    #[test]
    fn a_called_off_job_that_left_the_queue_is_forgotten() {
        let mut turns = SearchTurns::default();
        let queue = jobs(1..=4);
        let waiting: Vec<_> = queue.iter().collect();
        turns.start(&waiting, Duration::MAX).call_off(3);
        let without: Vec<_> = queue.iter().filter(|job| job.job_id != 3).collect();
        drop(turns.start(&without, Duration::MAX));
        assert!(!turns.start(&waiting, Duration::MAX).was_called_off(3));
    }

    #[test]
    fn a_pass_that_reaches_everyone_keeps_queue_order() {
        let mut turns = SearchTurns::default();
        for _ in 0..2 {
            assert_eq!(pass(&mut turns, &jobs(1..=4), true), [1, 2, 3, 4]);
        }
        assert_eq!(pass(&mut turns, &jobs(1..=2), false), [1, 2]);
        assert!(turns.missed.is_empty());
    }

    #[test]
    fn missed_jobs_alternate_with_the_front_until_all_had_a_turn() {
        let mut turns = SearchTurns::default();
        let queue = jobs(1..=6);
        assert_eq!(pass(&mut turns, &queue, false), [1, 2]);
        assert_eq!(turns.missed, [3, 4, 5, 6]);
        assert_eq!(pass(&mut turns, &queue, false), [1, 3]);
        assert_eq!(pass(&mut turns, &queue, true), [1, 4, 2, 5, 3, 6]);
        assert!(turns.missed.is_empty());
        for expected in [[1, 2], [1, 3], [1, 4], [1, 5], [1, 6], [1, 2]] {
            assert_eq!(pass(&mut turns, &queue, false), expected);
        }
    }

    #[test]
    fn the_front_of_the_queue_goes_first_even_when_it_was_missed() {
        let mut turns = SearchTurns::default();
        pass(&mut turns, &jobs(1..=5), false);
        assert_eq!(pass(&mut turns, &jobs([3, 4, 5, 9]), true), [3, 4, 5, 9]);
        pass(&mut turns, &jobs(1..=5), false);
        assert_eq!(pass(&mut turns, &jobs([7, 1, 2, 3, 4]), false), [7, 3]);
        assert_eq!(turns.missed, [4]);
    }

    #[test]
    fn a_job_that_wants_no_turn_uses_none() {
        let mut turns = SearchTurns::default();
        let queue = jobs(1..=6);
        pass(&mut turns, &queue, false);
        let refs: Vec<_> = queue.iter().collect();
        let mut next = turns.start(&refs, Duration::ZERO);
        let wants = |job: &Job| ![1, 3, 5].contains(&job.job_id);
        assert_eq!(next.next(wants).unwrap().job_id, 2);
        assert_eq!(next.next(wants).unwrap().job_id, 4);
        assert!(next.next(wants).is_none());
        assert_eq!(next.out_of_time(), Some(1), "only 6 was not reached");
        drop(next);
        assert_eq!(turns.missed, [6]);
    }

    #[test]
    fn a_pass_that_ends_early_keeps_the_jobs_still_missed() {
        let mut turns = SearchTurns::default();
        let queue = jobs(1..=5);
        pass(&mut turns, &queue, false);
        let refs: Vec<_> = queue.iter().collect();
        let mut ended_by_eviction = turns.start(&refs, Duration::MAX);
        assert_eq!(ended_by_eviction.next(|_| true).unwrap().job_id, 1);
        assert_eq!(ended_by_eviction.next(|_| true).unwrap().job_id, 3);
        assert_eq!(ended_by_eviction.out_of_time(), None);
        drop(ended_by_eviction);
        assert_eq!(turns.missed, [4, 5]);
    }

    #[test]
    fn jobs_that_left_the_queue_are_not_carried_over() {
        let mut turns = SearchTurns::default();
        pass(&mut turns, &jobs(1..=6), false);
        let queue = jobs([1, 4, 5, 7]);
        let refs: Vec<_> = queue.iter().collect();
        let mut next = turns.start(&refs, Duration::ZERO);
        while next.next(|_| true).is_some() {}
        assert_eq!(next.out_of_time(), Some(2), "5 and the newcomer 7");
        drop(next);
        assert_eq!(turns.missed, [5]);
        assert!(pass(&mut turns, &[], true).is_empty());
    }
}
