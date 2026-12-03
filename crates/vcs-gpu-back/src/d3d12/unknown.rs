//! Why a barrier names a resource the host does not know (#81). Such a barrier is dropped;
//! what the host last knew of the number says why, and whether dropping it is right:
//!
//! - a texture the card only reads, whose copy is not made yet (made when a view first
//!   names it, then filled from title memory): nothing to move, the copy starts anew;
//! - a buffer: title buffers live in `mem`'s card copy of title memory, not as host
//!   resources, and that memory is ordered by its own barrier between the works that write
//!   and then use it ([`crate::barrier::title_memory_between`]), so the title's barrier
//!   on a buffer has nothing left to do. Dropped as expected: counted, never warned of;
//! - a texture the title released;
//! - a texture whose host copy the host refused;
//! - a number never told (created later in submission order, or never created).

use std::collections::{HashMap, HashSet};

use vcs_graph::ResourceId;

/// The reasons, in the order they are counted.
pub const REASONS: [&str; 5] = [
    "a read-only texture with no copy yet",
    "a buffer",
    "released",
    "its host copy refused",
    "never told",
];

/// What happened last to a number the host has no resource of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gone {
    Released,
    Refused,
}

/// The numbers the host was told of but holds no resource for, and the barriers dropped
/// by reason.
#[derive(Default)]
pub struct Unknown {
    buffers: HashSet<ResourceId>,
    gone: HashMap<ResourceId, Gone>,
    counts: [u64; REASONS.len()],
}

/// Past this many released or refused numbers kept, the oldest knowledge is let go (a
/// barrier on one then counts as never told).
const KEPT: usize = 1 << 20;

impl Unknown {
    /// The title created buffer `id`.
    pub fn buffer(&mut self, id: ResourceId) {
        self.gone.remove(&id);
        self.buffers.insert(id);
    }

    /// The host refused a copy of texture `id`.
    pub fn refused(&mut self, id: ResourceId) {
        self.keep(id, Gone::Refused);
    }

    /// The title released `id`.
    pub fn released(&mut self, id: ResourceId) {
        self.buffers.remove(&id);
        self.keep(id, Gone::Released);
    }

    fn keep(&mut self, id: ResourceId, gone: Gone) {
        if self.gone.len() >= KEPT {
            self.gone.clear();
        }
        self.gone.insert(id, gone);
    }

    /// Counts a barrier dropped on `id` (`read_only`: a texture the card only reads whose
    /// copy is not made yet); its reason, and whether to say it: the first of its reason,
    /// unless a buffer (expected).
    pub fn note(&mut self, id: ResourceId, read_only: bool) -> (&'static str, bool) {
        let i = if read_only {
            0
        } else if self.buffers.contains(&id) {
            1
        } else {
            match self.gone.get(&id) {
                Some(Gone::Released) => 2,
                Some(Gone::Refused) => 3,
                None => 4,
            }
        };
        self.counts[i] += 1;
        (REASONS[i], self.counts[i] == 1 && i != 1)
    }

    /// Barriers dropped so far, by reason (only reasons met).
    #[must_use]
    pub fn counts(&self) -> Vec<(&'static str, u64)> {
        REASONS.iter().zip(self.counts).filter(|(_, n)| *n > 0).map(|(&r, n)| (r, n)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #81: each barrier on a number the host holds no resource for is counted under why:
    /// a read-only texture not made yet, a buffer, released, refused, or never told. The
    /// first of each why is said, but a buffer's (title memory has its own barrier).
    #[test]
    fn barriers_on_unknown_resources_are_counted_by_why() {
        let mut u = Unknown::default();
        u.buffer(ResourceId(1));
        u.released(ResourceId(2));
        u.refused(ResourceId(3));
        assert_eq!(u.note(ResourceId(9), true), (REASONS[0], true));
        assert_eq!(u.note(ResourceId(1), false), (REASONS[1], false), "a buffer's is expected: not said");
        assert_eq!(u.note(ResourceId(2), false), (REASONS[2], true));
        assert_eq!(u.note(ResourceId(3), false), (REASONS[3], true));
        assert_eq!(u.note(ResourceId(4), false), (REASONS[4], true));
        assert_eq!(u.note(ResourceId(4), false), (REASONS[4], false), "said once");
        // A released buffer is released; a number made again is a buffer again.
        u.released(ResourceId(1));
        assert_eq!(u.note(ResourceId(1), false).0, REASONS[2]);
        u.buffer(ResourceId(2));
        assert_eq!(u.note(ResourceId(2), false).0, REASONS[1]);
        assert_eq!(
            u.counts(),
            vec![(REASONS[0], 1), (REASONS[1], 2), (REASONS[2], 2), (REASONS[3], 1), (REASONS[4], 2)]
        );
    }
}
