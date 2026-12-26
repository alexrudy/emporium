//! Types and functions to manage backup expiration policies.

use std::any::type_name;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::hash::Hash;
use std::{cmp, fmt};

use jiff::{Span, civil::Date};
use serde::Deserialize;

use crate::Epoch;

trait Bucket {
    fn insert(&mut self, epoch: Epoch);
    fn values(&self) -> BTreeSet<Epoch>;

    #[allow(dead_code)]
    fn len(&self) -> usize {
        self.values().len()
    }

    #[allow(dead_code)]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn name(&self) -> &str {
        type_name::<Self>()
    }
}

/// Collect all backups which belong to a single bucket
struct ExpirationBucket<D> {
    extract: Box<dyn Fn(Epoch) -> D>,
    horizon: D,
    backups: BTreeMap<D, Epoch>,
}

impl<D> fmt::Debug for ExpirationBucket<D>
where
    D: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExpirationBucket")
            .field("horizon", &self.horizon)
            .field("backups", &self.backups)
            .finish()
    }
}

fn weeks_since_year_start(date: Epoch) -> i64 {
    i64::from((Date::from(date).day_of_year() - 1) / 7)
}

/// The date `span` before `origin`, or the earliest date there is if the span
/// reaches back past it, so that a very long retention keeps everything.
fn before(origin: Date, span: Result<Span, jiff::Error>) -> Date {
    span.and_then(|span| origin.checked_sub(span))
        .unwrap_or(Date::MIN)
}

impl ExpirationBucket<()> {
    fn daily(origin: Date, days: u32) -> ExpirationBucket<Epoch> {
        let extract = { |epoch: Epoch| epoch };

        ExpirationBucket {
            extract: Box::new(extract),
            horizon: before(origin, Span::new().try_days(days)).into(),
            backups: Default::default(),
        }
    }

    fn weekly(origin: Date, weeks: u32) -> ExpirationBucket<(i32, i64)> {
        let extract = { |epoch: Epoch| (epoch.year(), weeks_since_year_start(epoch)) };

        let horizon = (extract)(before(origin, Span::new().try_weeks(weeks)).into());

        ExpirationBucket {
            extract: Box::new(extract),
            horizon,
            backups: Default::default(),
        }
    }

    fn monthly(origin: Date, months: u32) -> ExpirationBucket<(i32, u32)> {
        let extract = {
            |epoch: Epoch| {
                let month = epoch.month();
                let year = epoch.year();
                (year, month)
            }
        };

        let horizon = Epoch::from(before(origin, Span::new().try_months(months)));

        ExpirationBucket {
            extract: Box::new(extract),
            horizon: (horizon.year(), horizon.month()),
            backups: Default::default(),
        }
    }

    fn yearly(origin: Date, years: u32) -> ExpirationBucket<i32> {
        let extract = { |epoch: Epoch| epoch.year() };

        let horizon = i32::from(origin.year()).saturating_sub_unsigned(years);

        ExpirationBucket {
            extract: Box::new(extract),
            horizon,
            backups: Default::default(),
        }
    }
}

impl<D> Bucket for ExpirationBucket<D>
where
    D: Ord + Eq + Hash,
{
    fn insert(&mut self, epoch: Epoch) {
        let bucket = (self.extract)(epoch);

        if bucket >= self.horizon {
            let current = self.backups.entry(bucket).or_insert(epoch);
            *current = cmp::min(epoch, *current);
        }
    }

    fn values(&self) -> BTreeSet<Epoch> {
        self.backups.values().copied().collect()
    }

    fn len(&self) -> usize {
        self.backups.len()
    }

    fn is_empty(&self) -> bool {
        self.backups.is_empty()
    }
}

#[derive(Default)]
struct Policy {
    policies: Vec<Box<dyn Bucket>>,
    epochs: BTreeSet<Epoch>,
}

impl fmt::Debug for Policy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Policy {{")?;
        for policy in &self.policies {
            writeln!(f, "  {}", policy.name())?;

            let mut epochs = policy.values().into_iter().collect::<Vec<_>>();
            epochs.sort();
            for epoch in epochs {
                writeln!(f, "    {epoch:?}")?;
            }
        }
        writeln!(f, "}}")?;
        Ok(())
    }
}

impl Policy {
    fn new(policies: Vec<Box<dyn Bucket>>) -> Self {
        Policy {
            policies,
            epochs: Default::default(),
        }
    }

    fn insert(&mut self, epoch: Epoch) {
        self.epochs.insert(epoch);
        for policy in &mut self.policies {
            policy.insert(epoch)
        }
    }

    fn expired(&self) -> BTreeSet<Epoch> {
        let mut expired = self.epochs.clone();
        for policy in &self.policies {
            for retained in &policy.values() {
                expired.remove(retained);
            }
        }

        expired
    }
}

/// A policy for the number of days, weeks, months, and years to retain backups.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct ExpirationPolicy {
    /// The number of days to retain backups
    pub days: u32,

    /// The number of weeks to retain weekly backups
    pub weeks: u32,

    /// The number of months to retain monthly backups
    pub months: u32,

    /// The number of years to retain yearly backups
    pub years: u32,
}

impl Default for ExpirationPolicy {
    fn default() -> Self {
        ExpirationPolicy {
            days: 7,
            weeks: 8,
            months: 12,
            years: 10,
        }
    }
}

impl ExpirationPolicy {
    fn policies(&self, origin: Date) -> Policy {
        let policies: Vec<Box<dyn Bucket>> = vec![
            Box::new(ExpirationBucket::daily(origin, self.days)),
            Box::new(ExpirationBucket::weekly(origin, self.weeks)),
            Box::new(ExpirationBucket::monthly(origin, self.months)),
            Box::new(ExpirationBucket::yearly(origin, self.years)),
        ];

        Policy::new(policies)
    }

    /// Determine which backups have expired based on the policy.
    pub fn expired<I>(&self, origin: Epoch, iterator: I) -> BTreeSet<Epoch>
    where
        I: Iterator<Item = Epoch>,
    {
        let mut policy = self.policies(origin.into());
        for epoch in iterator {
            policy.insert(epoch);
        }

        policy.expired()
    }
}

#[cfg(test)]
mod test {
    use jiff::{ToSpan, civil::date};

    use super::*;

    macro_rules! date {
        ($year:tt / $month:tt / $day:tt) => {
            date($year, $month, $day)
        };
    }

    fn year(n: i16) -> Vec<Epoch> {
        let start = date!(2010 / 1 / 1);

        (0..)
            .map(|d: i64| start.checked_add(d.days()).unwrap())
            .take_while(|date| date.year() < 2010 + n)
            .map(|date| date.into())
            .collect()
    }

    #[test]
    fn default_policy() {
        let policy_config = ExpirationPolicy::default();
        let origin = date!(2010 / 12 / 31);

        let mut policy = policy_config.policies(origin);

        for epoch in year(1) {
            policy.insert(epoch);
        }
        eprintln!("{policy:?}");
        assert_eq!(policy.policies[0].len(), 8, "daily");
        assert_eq!(policy.policies[1].len(), 9, "weekly");
        assert_eq!(policy.policies[2].len(), 12, "monthly");
        assert_eq!(policy.policies[3].len(), 1, "yearly");

        let expired = policy_config.expired(origin.into(), year(1).into_iter());
        assert!(expired.contains(&date!(2010 / 1 / 2).into()));
        assert!(expired.contains(&date!(2010 / 12 / 20).into()));
    }

    #[test]
    fn default_policy_multiyear() {
        let policy_config = ExpirationPolicy::default();
        let origin = date!(2015 / 12 / 31);

        let mut policy = policy_config.policies(origin);

        for epoch in year(6) {
            policy.insert(epoch);
        }

        assert_eq!(policy.policies[0].len(), 8, "daily");
        assert_eq!(policy.policies[1].len(), 9, "weekly");
        assert_eq!(policy.policies[2].len(), 13, "monthly");
        assert_eq!(policy.policies[3].len(), 6, "yearly");

        let expired = policy_config.expired(origin.into(), year(6).into_iter());
        assert!(expired.contains(&date!(2015 / 1 / 2).into()));
        assert!(expired.contains(&date!(2015 / 12 / 20).into()));
    }

    #[test]
    fn very_long_policy_keeps_everything() {
        let policy = ExpirationPolicy {
            days: u32::MAX,
            weeks: u32::MAX,
            months: u32::MAX,
            years: u32::MAX,
        };

        let expired = policy.expired(date!(2015 / 12 / 31).into(), year(1).into_iter());
        assert!(expired.is_empty(), "{expired:?}");
    }

    #[test]
    fn apply_sequentially() {
        let policy_config = ExpirationPolicy::default();
        let origin = date!(2015 / 12 / 31);

        let mut storage: BTreeSet<Epoch> = year(6).into_iter().collect();

        for i in 1..90 {
            let today = origin.checked_add(i.days()).unwrap();
            storage.insert(today.into());

            let mut policy = policy_config.policies(today);
            for epoch in &storage {
                policy.insert(*epoch);
            }

            assert_eq!(policy.policies[0].len(), 8, "daily");
            assert!(policy.policies[1].len() >= 9, "weekly");
            assert_eq!(policy.policies[2].len(), 13, "monthly");
            assert_eq!(policy.policies[3].len(), 7, "yearly");

            let expired = policy.expired();
            for epoch in expired {
                storage.remove(&epoch);
            }
        }

        assert!(storage.contains(&date!(2015 / 1 / 1).into()));
        assert!(!storage.contains(&date!(2015 / 2 / 1).into()));
        assert!(storage.contains(&date!(2015 / 4 / 1).into()));
    }
}
