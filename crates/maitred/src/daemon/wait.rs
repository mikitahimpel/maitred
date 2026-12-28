//! How long a request waited for its lock and on what, for the log. It shows which limit
//! holds work back: the lock's capacity or the Mac's load.

use std::time::{Duration, Instant};

use crate::admission::Refusal;

/// Waits shorter than this are not worth a mention.
const NOTABLE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
enum Cause {
    Queue,
    Capacity,
    Load,
}

impl Cause {
    fn of(refusal: &Refusal) -> Cause {
        match refusal {
            Refusal::Queue(_) => Cause::Queue,
            Refusal::Capacity(_) => Cause::Capacity,
            Refusal::Load(_) => Cause::Load,
        }
    }
}

pub(super) struct Wait {
    since: Instant,
    checked: Instant,
    cause: Option<Cause>,
    queue: Duration,
    capacity: Duration,
    load: Duration,
}

impl Wait {
    pub(super) fn new() -> Wait {
        let now = Instant::now();
        Wait {
            since: now,
            checked: now,
            cause: None,
            queue: Duration::ZERO,
            capacity: Duration::ZERO,
            load: Duration::ZERO,
        }
    }

    /// Charges the time since the last check to what blocked the request then, and notes
    /// what blocks it now: `None` once it may go.
    pub(super) fn note(&mut self, refusal: Option<&Refusal>) {
        let now = Instant::now();
        let spent = now - self.checked;
        match self.cause {
            Some(Cause::Queue) => self.queue += spent,
            Some(Cause::Capacity) => self.capacity += spent,
            Some(Cause::Load) => self.load += spent,
            None => {}
        }
        self.checked = now;
        self.cause = refusal.map(Cause::of);
    }

    /// Such as "after waiting 3m12s: 2m40s for a free lock, 32s on load".
    pub(super) fn summary(&self) -> Option<String> {
        let total = self.since.elapsed();
        if total < NOTABLE {
            return None;
        }
        let parts = [
            (self.capacity, "for a free lock"),
            (self.load, "on load"),
            (self.queue, "behind others in the queue"),
        ];
        let named: Vec<String> = parts
            .iter()
            .filter(|(spent, _)| *spent >= NOTABLE)
            .map(|(spent, what)| format!("{} {what}", duration(*spent)))
            .collect();
        let mut summary = format!("after waiting {}", duration(total));
        if !named.is_empty() {
            summary.push_str(&format!(": {}", named.join(", ")));
        }
        Some(summary)
    }
}

/// A length of time as "42s", "3m12s" or "2h05m".
pub(super) fn duration(spent: Duration) -> String {
    let seconds = spent.as_secs();
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_as_seconds_minutes_or_hours() {
        assert_eq!(duration(Duration::from_secs(42)), "42s");
        assert_eq!(duration(Duration::from_secs(192)), "3m12s");
        assert_eq!(duration(Duration::from_secs(7500)), "2h05m");
    }

    #[test]
    fn time_goes_to_what_blocked_the_request() {
        let mut wait = Wait::new();
        wait.note(Some(&Refusal::Capacity(String::new())));
        wait.checked -= Duration::from_secs(5);
        wait.note(Some(&Refusal::Load(String::new())));
        wait.checked -= Duration::from_secs(2);
        wait.since -= Duration::from_secs(7);
        wait.note(None);
        assert_eq!(wait.capacity.as_secs(), 5);
        assert_eq!(wait.load.as_secs(), 2);
        let summary = wait.summary().unwrap();
        assert_eq!(summary, "after waiting 7s: 5s for a free lock, 2s on load");
    }
}
