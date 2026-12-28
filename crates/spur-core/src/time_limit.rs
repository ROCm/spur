// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The range a job's time limit may have.

use chrono::Duration;
use serde::{Deserialize, Deserializer};

use crate::config::{parse_time_limit, parse_time_seconds, ConfigError};

/// The longest time limit a job may have, about 68 years: a 32-bit number of seconds, as in Slurm.
/// The scheduler adds limits to dates, and `chrono` panics when a sum is out of range.
pub const MAX_TIME_LIMIT: Duration = Duration::seconds(i32::MAX as i64);

/// Why a requested time limit is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TimeLimitError {
    #[error("requested time limit must not be negative")]
    Negative,
    #[error("requested time limit must be at most {} minutes", MAX_TIME_LIMIT.num_minutes())]
    TooLong,
}

pub fn check_time_limit(limit: Duration) -> Result<(), TimeLimitError> {
    if limit < Duration::zero() {
        return Err(TimeLimitError::Negative);
    }
    if limit > MAX_TIME_LIMIT {
        return Err(TimeLimitError::TooLong);
    }
    Ok(())
}

/// Reads the limit that a user asks for in `field`: `None` for no limit, which Slurm also writes
/// as -1. One that is too long is refused before it is sent, because a controller older than
/// [`check_time_limit`] would accept it, and could then schedule nothing.
pub fn parse_requested(field: &str, text: &str) -> Result<Option<Duration>, ConfigError> {
    if text.trim() == "-1" {
        return Ok(None);
    }
    let Some(seconds) = parse_time_limit(field, text, parse_time_seconds)? else {
        return Ok(None);
    };
    let limit = i64::try_from(seconds).ok().and_then(Duration::try_seconds);
    match limit.filter(|limit| *limit <= MAX_TIME_LIMIT) {
        Some(limit) => Ok(Some(limit)),
        None => Err(ConfigError::InvalidValue {
            field: field.into(),
            value: format!(
                "{text} (must be at most {} minutes)",
                MAX_TIME_LIMIT.num_minutes()
            ),
        }),
    }
}

/// `limit` rounded up to a whole minute, the finest that srun, salloc and REST ask for.
pub fn whole_minutes(limit: Duration) -> Duration {
    Duration::minutes((limit.num_seconds() + 59) / 60)
}

/// Reads a stored limit, brought into the range a job may have: older controllers stored any
/// limit, and a job that is already queued cannot be refused.
pub(crate) fn deserialize_stored<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
where
    D: Deserializer<'de>,
{
    let limit = Option::<Duration>::deserialize(deserializer)?;
    Ok(limit.map(|limit| limit.clamp(Duration::zero(), MAX_TIME_LIMIT)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{Job, JobSpec};
    use chrono::Utc;

    #[test]
    fn a_limit_is_accepted_up_to_the_maximum() {
        for limit in [Duration::zero(), Duration::hours(1), MAX_TIME_LIMIT] {
            assert_eq!(check_time_limit(limit), Ok(()), "{limit}");
        }
        assert_eq!(
            check_time_limit(MAX_TIME_LIMIT + Duration::seconds(1)),
            Err(TimeLimitError::TooLong)
        );
        assert_eq!(
            check_time_limit(Duration::seconds(-1)),
            Err(TimeLimitError::Negative)
        );
    }

    #[test]
    fn a_requested_limit_is_read_or_refused() {
        let read = |text| parse_requested("--time", text).map_err(|e| e.to_string());
        assert_eq!(read("0:30"), Ok(Some(Duration::seconds(30))));
        assert_eq!(read("35791394"), Ok(Some(Duration::minutes(35_791_394))));
        for unlimited in ["UNLIMITED", "infinite", "-1"] {
            assert_eq!(read(unlimited), Ok(None), "{unlimited}");
        }
        assert_eq!(
            read("1 hour"),
            Err("invalid value for --time: 1 hour".into())
        );
        // The second is a number of seconds that an i64 cannot hold.
        for too_long in ["35791395", "200000000000000000"] {
            let refusal =
                format!("invalid value for --time: {too_long} (must be at most 35791394 minutes)");
            assert_eq!(read(too_long), Err(refusal));
        }
    }

    #[test]
    fn a_limit_rounds_up_to_whole_minutes() {
        for (seconds, minutes) in [(0, 0), (1, 1), (60, 1), (61, 2)] {
            let rounded = whole_minutes(Duration::seconds(seconds));
            assert_eq!(rounded, Duration::minutes(minutes), "{seconds}");
        }
    }

    fn loaded(stored: serde_json::Value) -> Option<Duration> {
        serde_json::from_value::<JobSpec>(stored)
            .expect("a stored spec loads")
            .time_limit
    }

    /// An update could store a negative limit as well as an overlong one, and either can take a
    /// deadline out of range.
    #[test]
    fn a_stored_limit_out_of_range_loads_as_the_nearest_allowed() {
        let with_limit = |time_limit: Option<Duration>| {
            loaded(
                serde_json::to_value(JobSpec {
                    time_limit,
                    ..Default::default()
                })
                .expect("JobSpec serializes"),
            )
        };
        let huge = Duration::seconds(12_000_000_000_000);
        for overlong in [huge, Duration::MAX] {
            assert_eq!(with_limit(Some(overlong)), Some(MAX_TIME_LIMIT));
        }
        for negative in [Duration::seconds(-1), -huge, Duration::MIN] {
            assert_eq!(with_limit(Some(negative)), Some(Duration::zero()));
        }
        let in_range = [Duration::zero(), Duration::hours(1), MAX_TIME_LIMIT].map(Some);
        for kept in in_range.into_iter().chain([None]) {
            assert_eq!(with_limit(kept), kept);
        }
    }

    #[test]
    fn a_stored_spec_without_the_field_has_no_limit() {
        let mut stored = serde_json::to_value(JobSpec::default()).expect("JobSpec serializes");
        stored
            .as_object_mut()
            .expect("a map")
            .remove("time_limit")
            .expect("the field is written");
        assert_eq!(loaded(stored), None);
    }

    /// The enforcer makes this sum outside the scheduler's panic guard.
    #[test]
    fn the_maximum_has_a_deadline() {
        let start = Utc::now();
        let job = Job::new(1, JobSpec::default());
        assert_eq!(
            job.effective_deadline(start, MAX_TIME_LIMIT) - start,
            MAX_TIME_LIMIT
        );
    }
}
