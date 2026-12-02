//! The frame rate of a run, from the time between one present and the next: the average
//! and the "lows", the frame rate of the slowest 1 % and 0.1 % of frames (the frame times
//! of those frames averaged), as frame-rate counters show them. A low over fewer frames
//! than its share needs is the slowest frame alone.

use std::time::Duration;

/// Every present-to-present time of the run, in microseconds (4 bytes a frame: a 30 fps
/// hour is about 430 KB).
#[derive(Debug, Default)]
pub struct FrameTimes {
    us: Vec<u32>,
}

/// A frame rate over some frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fps {
    /// Frames measured.
    pub frames: usize,
    /// Frames over the time they took, a second.
    pub average: f64,
    /// The frame rate of the slowest 1 % of them.
    pub low_1: f64,
    /// The frame rate of the slowest 0.1 % of them.
    pub low_0_1: f64,
}

impl FrameTimes {
    /// One more present, `dt` after the one before.
    pub fn add(&mut self, dt: Duration) {
        self.us
            .push(u32::try_from(dt.as_micros()).unwrap_or(u32::MAX).max(1));
    }

    /// Presents measured so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.us.len()
    }

    /// Whether none was measured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.us.is_empty()
    }

    /// The frame rate over the presents from the `from`-th on (0: the whole run).
    #[must_use]
    pub fn fps(&self, from: usize) -> Option<Fps> {
        fps(self.us.get(from..)?)
    }
}

fn fps(us: &[u32]) -> Option<Fps> {
    if us.is_empty() {
        return None;
    }
    let rate = |frames: &[u32]| {
        let total: u64 = frames.iter().map(|&t| u64::from(t)).sum();
        frames.len() as f64 * 1e6 / total as f64
    };
    let mut slowest = us.to_vec();
    slowest.sort_unstable_by(|a, b| b.cmp(a));
    let low = |share: f64| {
        let n = ((us.len() as f64 * share).ceil() as usize).clamp(1, us.len());
        rate(&slowest[..n])
    };
    Some(Fps {
        frames: us.len(),
        average: rate(us),
        low_1: low(0.01),
        low_0_1: low(0.001),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn the_average_and_the_lows_of_steady_and_hitching_frames() {
        let mut t = FrameTimes::default();
        assert!(t.fps(0).is_none(), "nothing measured");
        // 999 frames of 10 ms and one of 100 ms: 1,000 frames in 10.09 s.
        for _ in 0..999 {
            t.add(ms(10));
        }
        t.add(ms(100));
        let f = t.fps(0).unwrap();
        assert_eq!(f.frames, 1000);
        assert!(close(f.average, 1000.0 / 10.09), "{f:?}");
        // The slowest 1 % is 10 frames: 100 ms and nine of 10 ms, 190 ms.
        assert!(close(f.low_1, 10.0 / 0.19), "{f:?}");
        // The slowest 0.1 % is one frame: 100 ms, 10 fps.
        assert!(close(f.low_0_1, 10.0), "{f:?}");
        // From a later frame on: only what came after (fewer frames than a share: the
        // slowest alone).
        let tail = t.fps(999).unwrap();
        assert_eq!(tail.frames, 1);
        assert!(close(tail.average, 10.0) && close(tail.low_1, 10.0) && close(tail.low_0_1, 10.0));
        assert!(t.fps(1000).is_none() && t.fps(5000).is_none());
    }

    #[test]
    fn a_low_averages_its_share_of_the_slowest_frames() {
        let mut t = FrameTimes::default();
        // 2,000 frames: two of 50 ms, the rest 10 ms.
        for i in 0..2000 {
            t.add(ms(if i == 7 || i == 1500 { 50 } else { 10 }));
        }
        let f = t.fps(0).unwrap();
        // 1 % is 20 frames: two of 50 ms and 18 of 10 ms, 280 ms.
        assert!(close(f.low_1, 20.0 / 0.28), "{f:?}");
        // 0.1 % is 2 frames: both of 50 ms.
        assert!(close(f.low_0_1, 20.0), "{f:?}");
    }
}
