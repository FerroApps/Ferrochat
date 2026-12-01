//! Video call policy, pure and unit tested: the quality ladder, the
//! congestion adapter the app runs on receiver feedback, and the keyframe
//! clock the encoder (in the `ferrochat-player` helper) follows.
//!
//! The frame rate never changes: the library stamps every access unit with
//! a fixed RTP step ([`crate::net::call::VIDEO_FPS`]), so adapting means
//! changing the picture size and the bitrate only.

/// One rung of the quality ladder: the box the picture is fitted into
/// (aspect kept, even sides) and the target bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Level {
    /// Widest picture.
    pub width: u32,
    /// Tallest picture.
    pub height: u32,
    /// Target bitrate (bits per second).
    pub bitrate: u32,
}

/// Camera ladder. WhatsApp starts low and climbs up to 1280x720.
pub const LEVELS: [Level; 5] = [
    Level {
        width: 320,
        height: 180,
        bitrate: 200_000,
    },
    Level {
        width: 480,
        height: 270,
        bitrate: 350_000,
    },
    Level {
        width: 640,
        height: 360,
        bitrate: 600_000,
    },
    Level {
        width: 960,
        height: 540,
        bitrate: 1_000_000,
    },
    Level {
        width: 1280,
        height: 720,
        bitrate: 1_600_000,
    },
];
/// Where a call starts: 640x360.
pub const START_LEVEL: u8 = 2;
/// The top rung.
pub const MAX_LEVEL: u8 = (LEVELS.len() - 1) as u8;

/// Shared screens favour sharpness over motion: one rung bigger than the
/// camera at the same level (capped at 1280 wide), with the bitrate of
/// that rung.
pub fn target(level: u8, screen: bool) -> Level {
    let i = usize::from(level.min(MAX_LEVEL));
    if screen {
        LEVELS[(i + 1).min(LEVELS.len() - 1)]
    } else {
        LEVELS[i]
    }
}

/// `fraction_lost` (1/256 units) above which the link is congested (~10 %).
const LOSS_BAD: u8 = 26;
/// `fraction_lost` below which the link is clean (~2 %).
const LOSS_GOOD: u8 = 5;
/// Never step down more often than this.
const DOWN_GAP_MS: u64 = 2_000;
/// A clean link must last this long before stepping up.
const UP_AFTER_MS: u64 = 10_000;

/// Picks the ladder rung from receiver feedback: down fast on loss or
/// relay back-pressure, up slowly after a clean stretch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adapter {
    level: u8,
    last_change_ms: Option<u64>,
    good_since_ms: Option<u64>,
}

impl Default for Adapter {
    fn default() -> Self {
        Self {
            level: START_LEVEL,
            last_change_ms: None,
            good_since_ms: None,
        }
    }
}

impl Adapter {
    /// The current rung.
    pub fn level(&self) -> u8 {
        self.level
    }

    fn change(&mut self, level: u8, now_ms: u64) -> Option<u8> {
        self.level = level;
        self.last_change_ms = Some(now_ms);
        self.good_since_ms = None;
        Some(level)
    }

    /// One feedback report. Returns the new rung when it changes.
    pub fn feedback(&mut self, loss: Option<u8>, dropped: u32, now_ms: u64) -> Option<u8> {
        let since_change = self.last_change_ms.map(|t| now_ms.saturating_sub(t));
        let bad = dropped > 0 || loss.is_some_and(|l| l > LOSS_BAD);
        if bad {
            self.good_since_ms = None;
            if self.level > 0 && since_change.is_none_or(|d| d >= DOWN_GAP_MS) {
                return self.change(self.level - 1, now_ms);
            }
            return None;
        }
        match loss {
            Some(l) if l <= LOSS_GOOD => {
                let since = *self.good_since_ms.get_or_insert(now_ms);
                if self.level < MAX_LEVEL
                    && now_ms.saturating_sub(since) >= UP_AFTER_MS
                    && since_change.is_none_or(|d| d >= UP_AFTER_MS)
                {
                    return self.change(self.level + 1, now_ms);
                }
            }
            // Some loss, not enough to step down: no climbing either.
            Some(_) => self.good_since_ms = None,
            None => {}
        }
        None
    }
}

/// Every this long a keyframe is sent anyway, so a receiver that lost one
/// recovers without asking.
pub const KEYFRAME_INTERVAL_MS: u64 = 4_000;
/// Keyframe requests (PLI / FIR) closer together than this share one
/// keyframe: a receiver repeats its request until the keyframe arrives.
pub const KEYFRAME_MIN_GAP_MS: u64 = 300;

/// When the encoder must produce an IDR: the first frame, on request (at
/// most one per [`KEYFRAME_MIN_GAP_MS`]) and every
/// [`KEYFRAME_INTERVAL_MS`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Keyframes {
    last_ms: Option<u64>,
    pending: bool,
}

impl Keyframes {
    /// The receiver (or a source switch) needs a keyframe.
    pub fn request(&mut self) {
        self.pending = true;
    }

    /// Start over: the next frame is a keyframe (new encoder, new size).
    pub fn reset(&mut self) {
        self.last_ms = None;
        self.pending = false;
    }

    /// Must the frame encoded at `now_ms` be a keyframe? When it must, it
    /// counts as sent.
    pub fn due(&mut self, now_ms: u64) -> bool {
        let due = match self.last_ms {
            None => true,
            Some(last) => {
                let gap = now_ms.saturating_sub(last);
                (self.pending && gap >= KEYFRAME_MIN_GAP_MS) || gap >= KEYFRAME_INTERVAL_MS
            }
        };
        if due {
            self.last_ms = Some(now_ms);
            self.pending = false;
        }
        due
    }

    /// The encoder produced a keyframe on its own (a new stream header).
    pub fn sent(&mut self, now_ms: u64) {
        self.last_ms = Some(now_ms);
        self.pending = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ladder_starts_at_360p_and_screens_get_a_bigger_box() {
        assert_eq!(target(START_LEVEL, false).width, 640);
        assert_eq!(target(START_LEVEL, true).width, 960);
        assert_eq!(target(MAX_LEVEL, true).width, 1280);
        assert_eq!(target(200, false), LEVELS[4]);
        // Every rung is 16:9 with even sides and climbs in bitrate.
        for w in LEVELS.windows(2) {
            assert!(w[0].bitrate < w[1].bitrate && w[0].width < w[1].width);
        }
        for l in LEVELS {
            assert_eq!(l.width * 9, l.height * 16);
            assert_eq!((l.width % 2, l.height % 2), (0, 0));
        }
    }

    #[test]
    fn loss_steps_down_at_once_but_not_twice_in_a_row() {
        let mut a = Adapter::default();
        assert_eq!(a.feedback(Some(60), 0, 1_000), Some(1));
        // Still bad a moment later: wait for the change to take effect.
        assert_eq!(a.feedback(Some(60), 0, 1_500), None);
        assert_eq!(a.feedback(Some(60), 0, 3_100), Some(0));
        // Nothing below the bottom rung.
        assert_eq!(a.feedback(None, 3, 9_000), None);
        assert_eq!(a.level(), 0);
    }

    #[test]
    fn relay_back_pressure_counts_as_congestion() {
        let mut a = Adapter::default();
        assert_eq!(a.feedback(None, 2, 0), Some(START_LEVEL - 1));
    }

    #[test]
    fn a_clean_link_climbs_slowly() {
        let mut a = Adapter::default();
        assert_eq!(a.feedback(Some(0), 0, 0), None);
        assert_eq!(a.feedback(Some(2), 0, 5_000), None);
        assert_eq!(a.feedback(Some(1), 0, 10_000), Some(3));
        // The next step needs another clean stretch.
        assert_eq!(a.feedback(Some(0), 0, 12_000), None);
        assert_eq!(a.feedback(Some(0), 0, 20_000), None);
        assert_eq!(a.feedback(Some(0), 0, 22_000), Some(4));
        assert_eq!(a.feedback(Some(0), 0, 60_000), None);
        assert_eq!(a.level(), MAX_LEVEL);
    }

    #[test]
    fn moderate_loss_stops_the_climb() {
        let mut a = Adapter::default();
        a.feedback(Some(0), 0, 0);
        a.feedback(Some(15), 0, 6_000);
        assert_eq!(a.feedback(Some(0), 0, 11_000), None);
        assert_eq!(a.feedback(Some(0), 0, 21_000), Some(3));
    }

    #[test]
    fn keyframes_first_on_request_and_periodically() {
        let mut k = Keyframes::default();
        assert!(k.due(0), "the first frame is a keyframe");
        assert!(!k.due(50));
        // A request right after a keyframe shares it.
        k.request();
        assert!(!k.due(100));
        assert!(k.due(350), "honoured once the minimum gap passed");
        assert!(!k.due(400));
        // Periodic.
        assert!(!k.due(4_300));
        assert!(k.due(4_350));
        k.reset();
        assert!(k.due(4_400));
        k.sent(5_000);
        assert!(!k.due(5_050));
    }
}
