use crate::unix::log;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const ON_DELAY: Duration = Duration::from_secs(2);
const OFF_DELAY: Duration = Duration::from_secs(5);

struct Transition {
    active: bool,
    deadline: Instant,
    labels: BTreeSet<String>,
}

#[derive(Default)]
pub struct State {
    sent: Option<bool>,
    pending: Option<Transition>,
}

impl State {
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|change| change.deadline)
    }

    pub fn reset_timers(&mut self) {
        self.pending = None;
    }

    pub fn observe(&mut self, now: Instant, labels: BTreeSet<String>) {
        let active = !labels.is_empty();
        if let Some(change) = self.pending.as_mut() {
            if change.active == active {
                change.labels = labels;
                return;
            }
            if change.active {
                let elapsed = now.duration_since(change.deadline - ON_DELAY);
                log(&format!(
                    "ignored {:.1}s capture: {}",
                    elapsed.as_secs_f64(),
                    names(&change.labels)
                ));
            }
            self.pending = None;
        }
        if self.sent != Some(active) {
            let delay = match (active, self.sent) {
                (true, _) => ON_DELAY,
                (false, Some(true)) => OFF_DELAY,
                _ => Duration::ZERO, // Clear stale automatic state immediately on startup.
            };
            self.pending = Some(Transition {
                active,
                deadline: now + delay,
                labels,
            });
        }
    }

    pub fn due(&mut self, now: Instant) -> Option<bool> {
        if self.deadline()? > now {
            return None;
        }
        let change = self.pending.take()?;
        if change.active {
            log(&format!("dnd on: {}", names(&change.labels)));
        } else if self.sent == Some(true) {
            log("dnd off");
        }
        self.sent = Some(change.active);
        Some(change.active)
    }
}

fn names(labels: &BTreeSet<String>) -> String {
    labels
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_reconnects_and_duplicate_snapshots() {
        let t = Instant::now();
        let call = BTreeSet::from(["phone audio capture".to_owned()]);
        let mut state = State::default();
        state.observe(t, BTreeSet::new());
        assert_eq!(state.due(t), Some(false));
        state.observe(t, call.clone());
        let just_before_on = t + ON_DELAY - Duration::from_millis(1);
        assert_eq!(state.due(just_before_on), None);
        state.observe(just_before_on, BTreeSet::new());
        assert_eq!(state.due(t + ON_DELAY), None);
        let t = t + ON_DELAY;
        state.observe(t, call.clone());
        state.observe(t + Duration::from_secs(1), call.clone());
        assert_eq!(state.due(t + ON_DELAY), Some(true));
        let t = t + ON_DELAY;
        state.observe(t, BTreeSet::new());
        let just_before_off = t + OFF_DELAY - Duration::from_millis(1);
        assert_eq!(state.due(just_before_off), None);
        state.observe(just_before_off, call);
        assert_eq!(state.due(t + OFF_DELAY), None);
        let t = t + OFF_DELAY;
        state.observe(t, BTreeSet::new());
        assert_eq!(state.due(t + OFF_DELAY), Some(false));
        state.observe(t + OFF_DELAY, BTreeSet::new());
        assert_eq!(state.deadline(), None);
    }
}
