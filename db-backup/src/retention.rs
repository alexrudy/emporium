use std::time::Duration;

use jiff::{Timestamp, civil, tz::TimeZone};

pub(crate) const SUFFIX: &str = ".sqlite3.zst";

/// How the time is written in a snapshot's name.
const NAME_TIME: &str = "%Y%m%dT%H%M%S%.6fZ";

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The name of a snapshot made at `time`. Names sort by time.
pub(crate) fn name_at(time: Timestamp) -> String {
    format!("{}{SUFFIX}", time.strftime(NAME_TIME))
}

/// When the snapshot `name` was made, if it is a name of ours.
pub(crate) fn made_at(name: &str) -> Option<Timestamp> {
    let time = name.strip_suffix(SUFFIX)?;
    civil::DateTime::strptime(NAME_TIME, time)
        .ok()?
        .to_zoned_datetime(TimeZone::UTC)
        .ok()
        .map(|zoned| zoned.timestamp())
}

/// Which snapshots to keep. One is deleted only if neither rule keeps it.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    /// Keep every snapshot younger than this.
    pub keep_for: Duration,
    /// Keep this many of the newest, however old.
    pub keep_at_least: usize,
}

impl Default for Retention {
    fn default() -> Self {
        Retention {
            keep_for: 90 * DAY,
            keep_at_least: 30,
        }
    }
}

impl Retention {
    /// Which of `names`, oldest first, to delete at `now`. A name that does not say when it
    /// was made is not one of ours to delete.
    pub(crate) fn expired<'n>(&self, names: &'n [String], now: Timestamp) -> Vec<&'n str> {
        let ours: Vec<(&str, Timestamp)> = names
            .iter()
            .filter_map(|name| Some((name.as_str(), made_at(name)?)))
            .collect();
        // The newest is never deleted, whatever the settings.
        let old = ours.len().saturating_sub(self.keep_at_least.max(1));
        ours[..old]
            .iter()
            // A time in the future is not old.
            .filter(|(_, made)| {
                Duration::try_from(now.duration_since(*made)).is_ok_and(|age| age > self.keep_for)
            })
            .map(|(name, _)| *name)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(ages: &[u32], now: Timestamp) -> Vec<String> {
        ages.iter().map(|days| name_at(now - DAY * *days)).collect()
    }

    #[test]
    fn deletes_only_what_neither_rule_keeps() {
        let now = Timestamp::from_second(2_000_000_000).unwrap();
        let names = names(&[100, 95, 10, 1], now);
        let retention = Retention {
            keep_for: 90 * DAY,
            keep_at_least: 3,
        };

        assert_eq!(retention.expired(&names, now), [names[0].as_str()]);
    }

    #[test]
    fn keeps_the_newest_and_names_which_are_not_ours() {
        let now = Timestamp::from_second(2_000_000_000).unwrap();
        let mut names = names(&[100], now);
        names.push("notes.sqlite3.zst".into());
        let retention = Retention {
            keep_for: DAY,
            keep_at_least: 0,
        };

        assert!(retention.expired(&names, now).is_empty());
    }
}
