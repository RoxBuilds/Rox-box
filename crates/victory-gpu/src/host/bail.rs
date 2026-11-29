//! The card's bail word (`victory_shader::emit::card_bail`, `VICTORY_CARD_BAIL`):
//! raised when the card has run nothing for a while, so that compute loops
//! leave at once and the work in the queue drains.
//!
//! Why. A title's compute pass polls flags other groups set; a group cut at its
//! poll limit stores no flag, so the group that waits on it runs to its limit
//! too, and so on down the line: tens of seconds of reads with the card never
//! idle. Windows never resets such a card (it can be paused between
//! instructions), no fence moves, no frame is presented, and the title's own
//! watchdog ends the run. Every loop is bounded; what is missing is a way to
//! tell the card that this frame is lost anyway.
//!
//! How. The thread of the card's clock (`card_clock_watch`) waits for the
//! newest signal sent behind our lists, in slices, and asks [`Watch::look`]
//! after each: when the clock's fence has not moved for `VICTORY_CARD_BAIL_MS`
//! while signals are outstanding, the word is raised (dword
//! `victory_shader::emit::BAIL_WORD` of the buffer of cut loops, which every
//! compute program that counts its cut loops reads as it starts); once the
//! fence has reached the newest signal sent when it was raised (everything
//! queued then has run), it is cleared. Groups that start meanwhile hold every
//! loop to `victory_shader::emit::BAIL_ROUNDS` rounds: their part of the
//! picture is wrong for a frame or two, instead of the run ending.

use std::time::{Duration, Instant};

/// `VICTORY_CARD_BAIL_MS`: how long the card may run nothing before the bail
/// word is raised; 0 never.
pub(super) fn after() -> Option<Duration> {
    static AFTER: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *AFTER.get_or_init(|| {
        // `VICTORY_CARD_BAIL_MS`: milliseconds the card may finish nothing of ours, with work queued, before compute
        // loops are told to leave at once (`VICTORY_CARD_BAIL`); unset 2000 (Windows' own time for a hung card), `0`
        // never (as before).
        let ms = parse_ms(std::env::var("VICTORY_CARD_BAIL_MS").ok().as_deref());
        (ms > 0 && victory_shader::emit::card_bail()).then(|| Duration::from_millis(ms))
    })
}

/// `VICTORY_CARD_BAIL_MS`'s value ([`after`]): 2000 when unset or unreadable.
fn parse_ms(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(2000)
}

/// What a look at the card changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    /// The word is raised: the fence stood this long with signals outstanding.
    Raise(Duration),
    /// The word is cleared: it was up this long.
    Clear(Duration),
}

/// The state of the bail word, looked at by one thread.
#[derive(Debug)]
pub(super) struct Watch {
    after: Duration,
    /// The fence's value at the last look, and since when it has been that.
    seen: u64,
    since: Instant,
    /// While raised: the newest signal sent then, and when.
    raised: Option<(u64, Instant)>,
}

impl Watch {
    pub(super) fn new(after: Duration, now: Instant) -> Self {
        Watch { after, seen: 0, since: now, raised: None }
    }

    #[cfg(test)]
    fn raised(&self) -> bool {
        self.raised.is_some()
    }

    /// A look at `now`: the fence has `completed`, and `newest` signals have
    /// been sent behind lists of ours.
    pub(super) fn look(&mut self, now: Instant, completed: u64, newest: u64) -> Option<Change> {
        if completed != self.seen {
            self.seen = completed;
            self.since = now;
        }
        if let Some((until, at)) = self.raised {
            if completed >= until {
                self.raised = None;
                return Some(Change::Clear(now.saturating_duration_since(at)));
            }
            return None;
        }
        if completed >= newest {
            // Nothing outstanding: the card idles, it is not stuck.
            self.since = now;
            return None;
        }
        let stood = now.saturating_duration_since(self.since);
        if stood >= self.after {
            self.raised = Some((newest, now));
            return Some(Change::Raise(stood));
        }
        None
    }
}

/// Raises or clears the bail word as `change` says, and says so in the log.
pub(super) fn tell(change: Change, completed: u64, newest: u64) {
    match change {
        Change::Raise(stood) => {
            crate::host::gpu_split::card_bail(true);
            tracing::warn!(
                stood_ms = stood.as_millis() as u64,
                completed,
                newest,
                "the card has finished nothing of ours for a while with work queued: compute loops are told to leave \
                 at once until it has run what was queued (VICTORY_CARD_BAIL; VICTORY_CARD_BAIL_MS; the log's cut \
                 loops name the pipelines)"
            );
        }
        Change::Clear(held) => {
            crate::host::gpu_split::card_bail(false);
            tracing::warn!(
                held_ms = held.as_millis() as u64,
                completed,
                "the card has run what was queued: compute loops run to their limits again (VICTORY_CARD_BAIL)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// The freeze as a run had it: the card runs (the fence moves), then stands
    /// with signals outstanding; the word goes up once it has stood for the
    /// time allowed, not before, stays up while the fence moves but has not
    /// reached what was queued then, and comes down once it has. A card that
    /// stands with nothing outstanding (an idle one) never raises it.
    #[test]
    fn the_bail_word_goes_up_when_the_card_stands_and_down_when_it_caught_up() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + MS * ms as u32;
        let mut w = Watch::new(MS * 2000, t0);
        // Running: the fence follows the signals.
        assert_eq!(w.look(at(100), 10, 12), None);
        assert_eq!(w.look(at(300), 11, 14), None);
        // Stuck at 11 with 20 sent: not yet...
        assert_eq!(w.look(at(1000), 11, 20), None);
        assert_eq!(w.look(at(2299), 11, 20), None);
        // ...and up after two seconds of standing (from the last move, at 300).
        assert_eq!(w.look(at(2300), 11, 20), Some(Change::Raise(MS * 2000)));
        assert!(w.raised());
        assert_eq!(w.look(at(2400), 11, 21), None, "raised once");
        // The queue drains, but not to what was sent when it went up.
        assert_eq!(w.look(at(2450), 19, 21), None);
        assert!(w.raised());
        // Caught up with 20: down.
        assert_eq!(w.look(at(2500), 20, 21), Some(Change::Clear(MS * 200)));
        assert!(!w.raised());
        // Running again: the time stood is counted afresh.
        assert_eq!(w.look(at(4000), 20, 22), None);
        assert_eq!(w.look(at(4400), 21, 22), None);
        // Idle, nothing outstanding, for a long time: never up.
        assert_eq!(w.look(at(9000), 22, 22), None);
        assert_eq!(w.look(at(20000), 22, 22), None);
        // A signal sent after the idle stretch: the stand is counted from the
        // last look that found nothing outstanding, not from the idle start.
        assert_eq!(w.look(at(20100), 22, 23), None);
        assert_eq!(w.look(at(21900), 22, 23), None);
        assert_eq!(w.look(at(22000), 22, 23), Some(Change::Raise(MS * 2000)));
        // A device removed reads the highest value: down at once.
        assert!(matches!(w.look(at(22200), u64::MAX, 23), Some(Change::Clear(_))));
    }

    #[test]
    fn the_time_allowed_reads_as_documented() {
        assert_eq!(parse_ms(None), 2000);
        assert_eq!(parse_ms(Some(" 500 ")), 500);
        assert_eq!(parse_ms(Some("0")), 0);
        assert_eq!(parse_ms(Some("soon")), 2000);
    }
}
