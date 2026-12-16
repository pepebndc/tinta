//! The meeting clock. A meeting can have several recording sessions: the first one, and one more for each
//! resume. Each session starts at a wall clock time and at an offset on the meeting clock, so the audio,
//! the transcript, and the times of Meet events and chat messages line up across the sessions.

/// One recording session: its start on the wall clock, in epoch milliseconds, and its start on the meeting clock, in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Session {
    pub start_wall_ms: i64,
    pub offset_seconds: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MeetingClock {
    /// The sessions, in the order of their start.
    sessions: Vec<Session>,
}

impl MeetingClock {
    /// A clock with at least one session. The sessions can come in any order.
    pub fn new(mut sessions: Vec<Session>) -> Option<Self> {
        if sessions.is_empty() {
            return None;
        }
        sessions.sort_by_key(|s| s.start_wall_ms);
        Some(Self { sessions })
    }

    /// A clock with one session that starts at 0 on the meeting clock.
    pub fn single(start_wall_ms: i64) -> Self {
        Self { sessions: vec![Session { start_wall_ms, offset_seconds: 0.0 }] }
    }

    /// The time on the meeting clock, in seconds, of a wall clock time. A time belongs to the last session that
    /// started at or before it. A time before the first session gives a time before 0.
    pub fn seconds(&self, wall_ms: i64) -> f64 {
        let session = self.sessions.iter().rev().find(|s| s.start_wall_ms <= wall_ms).unwrap_or(&self.sessions[0]);
        session.offset_seconds + (wall_ms - session.start_wall_ms) as f64 / 1000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resumed_session_continues_the_meeting_clock() {
        let clock = MeetingClock::new(vec![
            Session { start_wall_ms: 5_000_000, offset_seconds: 600.0 },
            Session { start_wall_ms: 1_000_000, offset_seconds: 0.0 },
        ])
        .unwrap();
        assert_eq!(clock.seconds(1_000_000), 0.0);
        assert_eq!(clock.seconds(1_030_000), 30.0);
        // Between the sessions, a time still belongs to the first session.
        assert_eq!(clock.seconds(2_000_000), 1000.0);
        assert_eq!(clock.seconds(5_000_000), 600.0);
        assert_eq!(clock.seconds(5_010_000), 610.0);
        assert_eq!(clock.seconds(999_000), -1.0);
        assert!(MeetingClock::new(Vec::new()).is_none());
        assert_eq!(MeetingClock::single(7).seconds(1007), 1.0);
    }
}
