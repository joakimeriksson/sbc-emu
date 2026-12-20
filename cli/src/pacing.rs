//! `--fast-time`: real-time pacing that does not pay computation back as sleep.
//!
//! On one host thread the guest's clock counts instructions (1 ns each, over all cores), and an
//! idle guest's clock moves on with the wall clock, measured from an anchor (the moment a guest
//! at virtual time 0 would have started). A host faster than 1 G instructions/s puts the guest
//! ahead of the wall clock while it computes, and the next idle wait then lasts until the wall
//! clock has caught up: the computation is paid back as sleep. With `--fast-time` an idle wait
//! that starts with the guest ahead moves the anchor back by the lead first, so the lead counts
//! as passed. Guest time is untouched (it stays monotonic and only idle waits move it, as
//! before); a guest `sleep 1` still takes one second of wall time; but the guest's clock runs
//! ahead of the host's by all the lead it has built up.

use std::time::{Duration, Instant};

/// `--fast-time` on the command line, or `SBC_IDLE=fast-time` in the environment.
pub(crate) fn fast_time(args: &[String]) -> bool {
    args.iter().any(|a| a == "--fast-time") || std::env::var("SBC_IDLE").is_ok_and(|v| v == "fast-time")
}

/// `--no-catch-up` (or `SBC_IDLE=no-catch-up`): an idle guest's time passes with the wall clock, one
/// for one, and time it lost while computing is never made up by racing through idle time. For a
/// guest coupled to a world on its own clock (duck-sim's clocked bus): that world then moves at
/// the wall clock's pace whenever the guest idles, instead of in fast-forward after a busy boot.
pub(crate) fn no_catch_up(args: &[String]) -> bool {
    args.iter().any(|a| a == "--no-catch-up") || std::env::var("SBC_IDLE").is_ok_and(|v| v == "no-catch-up")
}

/// How much lag `--no-catch-up` still makes up: the host's idle sleeps overshoot (a 100 µs wait can
/// take a millisecond), thousands of times a second with a bus to poll, and forgiving those would
/// slow the guest's clock by a quarter. A computing stretch longer than this (a boot) is forgiven.
pub(crate) const CATCH_UP: Duration = Duration::from_millis(100);

/// The anchor for an idle wait under `--no-catch-up`: moved forward by the guest's lag behind the
/// wall clock beyond `CATCH_UP`, so the wall clock reads at most that much past `now` from here
/// on; unchanged when the guest is level, ahead or less behind. The wall clock it gives may go
/// back, towards the guest's time; the run loop never lets the guest's time go back.
pub(crate) fn without_lag(anchor: Instant, at: Instant, now: u64) -> Instant {
    let wall = at.saturating_duration_since(anchor);
    match wall.checked_sub(Duration::from_nanos(now) + CATCH_UP) {
        Some(lag) if !lag.is_zero() => anchor + lag,
        _ => anchor,
    }
}

/// The anchor for an idle wait that starts at host time `at` with the guest at virtual time
/// `now` (ns): moved back by the guest's lead over the wall clock (`at - anchor`), so the wall
/// clock reads `now` from here on; unchanged when the guest is not ahead. Never moves the
/// anchor forward, so the wall clock it gives never goes back.
pub(crate) fn without_lead(anchor: Instant, at: Instant, now: u64) -> Instant {
    let wall = at.saturating_duration_since(anchor);
    match Duration::from_nanos(now).checked_sub(wall) {
        Some(lead) if !lead.is_zero() => anchor.checked_sub(lead).unwrap_or(anchor),
        _ => anchor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_guest_ahead_loses_its_lead() {
        // the guest computed 3 s of virtual time in 1 s of wall time
        let anchor = Instant::now();
        let at = anchor + 1000 * MS;
        let moved = without_lead(anchor, at, 3_000_000_000);
        assert_eq!(at - moved, 3000 * MS, "the wall clock reads the guest's time");
        assert!(moved < anchor, "the anchor moves back, the wall clock forward");
    }

    #[test]
    fn no_catch_up_forgives_a_lag_and_keeps_a_lead() {
        // a boot that computed 14 s of virtual time in 90 s of wall time
        let anchor = Instant::now();
        let at = anchor + 90_000 * MS;
        let moved = without_lag(anchor, at, 14_000_000_000);
        assert_eq!(at - moved, 14_000 * MS + CATCH_UP, "the wall clock reads the guest's time, and the little it still makes up");
        assert_eq!(without_lag(anchor, at, 90_000_000_000), anchor, "level");
        assert_eq!(without_lag(anchor, at, 95_000_000_000), anchor, "ahead");
        assert_eq!(without_lag(anchor, at, 89_950_000_000), anchor, "50 ms of sleep overshoot is still made up");
    }

    #[test]
    fn a_guest_behind_or_level_keeps_the_anchor() {
        let anchor = Instant::now();
        let at = anchor + 1000 * MS;
        assert_eq!(without_lead(anchor, at, 400_000_000), anchor);
        assert_eq!(without_lead(anchor, at, 1_000_000_000), anchor);
        // an anchor after `at` (a restored snapshot at time 0 a moment later) is not a lead
        assert_eq!(without_lead(at, anchor, 0), at);
    }

    #[test]
    fn idle_waits_after_the_catch_up_take_their_guest_length() {
        // What the run loop does with the anchor: wait for the deadline's wall time, then move
        // the guest to the wall clock. Here the guest is 2 s ahead and asks to sleep 1 s.
        let anchor = Instant::now();
        let at = anchor + 500 * MS;
        let now = 2_500_000_000u64;
        let deadline = now + 1_000_000_000;
        let paced_wait = Duration::from_nanos(deadline) - (at - anchor);
        assert_eq!(paced_wait, 3000 * MS, "without --fast-time the lead is slept off too");
        let moved = without_lead(anchor, at, now);
        let fast_wait = Duration::from_nanos(deadline) - (at - moved);
        assert_eq!(fast_wait, 1000 * MS, "with it only the guest's own sleep is waited");
        // a later idle wait, the guest no longer ahead: nothing moves
        let later = at + 1000 * MS;
        assert_eq!(without_lead(moved, later, deadline), moved);
    }

    #[test]
    fn guest_time_is_monotonic_across_catch_ups() {
        // The guest's time after an idle wait is min(deadline, max(wall, now)), as in the run
        // loops; it never goes back, whatever the anchor does.
        let mut anchor = Instant::now();
        let mut now = 0u64;
        let mut at = anchor;
        // busy for 3 ms of wall, 7 ms of guest; then idle until 2 ms of guest time later
        for _ in 0..50 {
            at += 3 * MS;
            now += 7_000_000;
            anchor = without_lead(anchor, at, now);
            let deadline = now + 2_000_000;
            let wall = (at - anchor).as_nanos() as u64;
            assert_eq!(wall, now, "the wall clock caught up exactly");
            // the wait lasts 2 ms of host time
            at += 2 * MS;
            let wall = (at - anchor).as_nanos() as u64;
            let next = deadline.min(wall.max(now));
            assert!(next >= now);
            assert_eq!(next, deadline);
            now = next;
        }
        // 50 rounds of 7 ms busy and 2 ms asleep: the sleeps took their length, the busy time
        // was not paid back (paced, the wall would have been 50 * 9 ms too, but 7 of each 9
        // spent sleeping off the lead)
        assert_eq!(now, 50 * 9_000_000);
        assert_eq!(at - (anchor + Duration::from_nanos(now)), Duration::ZERO);
    }

    #[test]
    fn the_switch_is_read_from_the_command_line() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(fast_time(&args(&["run", "--board", "pi3b", "--fast-time"])));
        // (the environment is the process's: SBC_IDLE is not set in the test runs)
        if std::env::var_os("SBC_IDLE").is_none() {
            assert!(!fast_time(&args(&["run", "--board", "pi3b"])));
        }
    }
}
