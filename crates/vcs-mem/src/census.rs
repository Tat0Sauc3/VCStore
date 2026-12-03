//! The class census: how much of the title's memory is in each class now, how much of it
//! the title maps at more than one address, how long it has kept its class, and which of
//! it the fast classes left for later could take (#159).
//!
//! A snapshot, taken under `mem`'s lock (`VCSTORE_MEM_CENSUS`, off): it walks every
//! physical range with a class and asks the address space which views show it. Counts
//! only: no address leaves this module.
//!
//! What it says of the fast classes ([crate] documentation, "Left for later"):
//! - **Upload heap**: C→G (hot or cold) bytes shown at one address only, that have kept
//!   their class for [`STABLE_EPOCHS`] submissions. `mem` does not see the CPU read C→G
//!   memory (it is never guarded), so "never CPU-read" is not proven here: the figure is
//!   the most such a heap could take.
//! - **Card pools**: card-only (G) bytes that have kept their class for
//!   [`STABLE_EPOCHS`] submissions. A CPU access moves G out of its class, so these
//!   bytes were not touched by the CPU in that time.

use std::fmt::Write as _;

use crate::class::{Class, ClassBook, ClassCounters};
use crate::space::AddressSpace;
use crate::span::{PhysSpan, Span};

/// Submissions a range must keep its class to count as stable.
pub const STABLE_EPOCHS: u64 = 1_000;

/// One class in the census.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClassCensus {
    /// Physical bytes in the class.
    pub bytes: u64,
    /// Ranges (pieces of one class) holding them.
    pub ranges: u64,
    /// Bytes shown at two addresses or more.
    pub aliased: u64,
    /// Bytes in the class for [`STABLE_EPOCHS`] submissions or more.
    pub stable: u64,
    /// Stable bytes shown at one address only.
    pub stable_unaliased: u64,
}

/// Every class, and what `mem` counted under each since the start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Census {
    /// Submissions so far.
    pub epoch: u64,
    /// Per class, in [`Class::ALL`] order.
    pub per: [ClassCensus; 6],
    /// Class changes since the start.
    pub transitions: u64,
    /// Copies, faults and watched bytes per class since the start.
    pub counters: ClassCounters,
}

impl Census {
    /// The census of class `c`.
    #[must_use]
    pub const fn of(&self, c: Class) -> &ClassCensus {
        &self.per[c.index()]
    }

    /// The most an upload heap could take (module documentation).
    #[must_use]
    pub const fn upload_heap(&self) -> u64 {
        self.of(Class::HotCtoG).stable_unaliased + self.of(Class::ColdCtoG).stable_unaliased
    }

    /// What card pools could take (module documentation).
    #[must_use]
    pub const fn card_pools(&self) -> u64 {
        self.of(Class::G).stable
    }

    /// One log line: each class now, then what `mem` counted under it since `before` (an
    /// earlier census of the same run; the default for the whole run). Sizes in MiB,
    /// rounded up.
    #[must_use]
    pub fn line(&self, before: &Self) -> String {
        let mut out = format!(
            "epoch {} (+{}), class changes +{}, upload heap could take {} MiB, card pools {} MiB",
            self.epoch,
            self.epoch.saturating_sub(before.epoch),
            self.transitions.saturating_sub(before.transitions),
            mib(self.upload_heap()),
            mib(self.card_pools()),
        );
        for c in Class::ALL {
            let (now, was) = (self.counters.get(c), before.counters.get(c));
            let n = self.of(c);
            if n.bytes == 0 && now == was {
                continue;
            }
            let _ = write!(
                out,
                "; {}: {} MiB in {} ranges, aliased {}, stable {} (unaliased {}), faults +{}, in +{} MiB, landed +{} MiB, watched +{} MiB",
                name(c),
                mib(n.bytes),
                n.ranges,
                mib(n.aliased),
                mib(n.stable),
                mib(n.stable_unaliased),
                now.faults.saturating_sub(was.faults),
                mib(now.bytes_in.saturating_sub(was.bytes_in)),
                mib(now.bytes_out.saturating_sub(was.bytes_out)),
                mib(now.watched.saturating_sub(was.watched)),
            );
        }
        out
    }
}

/// Whole MiB, rounded up (a byte is not nothing).
const fn mib(bytes: u64) -> u64 {
    bytes.div_ceil(1 << 20)
}

/// The class's name in the log.
const fn name(c: Class) -> &'static str {
    match c {
        Class::G => "G",
        Class::HotCtoG => "CtoG hot",
        Class::ColdCtoG => "CtoG cold",
        Class::GtoC => "GtoC",
        Class::Interpreted => "interpreted",
        Class::S => "S",
    }
}

/// The census of `book`, with views from `space`.
#[must_use]
pub fn take(book: &ClassBook, space: &AddressSpace) -> Census {
    let epoch = book.epoch().0;
    let mut per = [ClassCensus::default(); 6];
    for (phys, record) in book.all() {
        let c = &mut per[record.class.index()];
        let len = phys.span.len();
        let aliased = aliased(phys, &space.views_of(phys));
        c.bytes += len;
        c.ranges += 1;
        c.aliased += aliased;
        if record.since.0.saturating_add(STABLE_EPOCHS) <= epoch {
            c.stable += len;
            c.stable_unaliased += len - aliased;
        }
    }
    Census { epoch, per, transitions: book.transitions().len() as u64, counters: book.counters() }
}

/// The bytes of `phys` that two or more of `views` show.
fn aliased(phys: PhysSpan, views: &[(Span, PhysSpan)]) -> u64 {
    // Each view's part of `phys` opens at its start and closes at its end; a sweep over
    // the edges finds where two or more are open.
    let mut edges: Vec<(u64, i32)> = views
        .iter()
        .filter(|(_, p)| p.backing == phys.backing)
        .filter_map(|(_, p)| {
            let (s, e) = (p.span.start.max(phys.span.start), p.span.end.min(phys.span.end));
            (s < e).then_some([(s, 1), (e, -1)])
        })
        .flatten()
        .collect();
    edges.sort_unstable();
    let (mut open, mut from, mut bytes) = (0, 0, 0);
    for (at, step) in edges {
        if open >= 2 {
            bytes += at - from;
        }
        open += step;
        from = at;
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::class::Cause;
    use crate::iface::Protection;
    use crate::span::Backing;

    fn p(b: u64, s: u64, e: u64) -> PhysSpan {
        PhysSpan::new(Backing::Section(b), Span::new(s, e))
    }

    #[test]
    fn aliased_bytes_are_where_two_views_overlap() {
        let va = Span::new(0, 1);
        let phys = p(1, 0x1000, 0x5000);
        assert_eq!(aliased(phys, &[(va, p(1, 0, 0x10000))]), 0, "one view");
        assert_eq!(aliased(phys, &[(va, p(1, 0, 0x10000)), (va, p(1, 0x2000, 0x3000))]), 0x1000);
        assert_eq!(aliased(phys, &[(va, p(1, 0, 0x2000)), (va, p(1, 0x3000, 0x8000))]), 0, "side by side");
        assert_eq!(aliased(phys, &[(va, p(1, 0, 0x10000)), (va, p(2, 0, 0x10000))]), 0, "another backing");
        let three = [(va, p(1, 0, 0x10000)), (va, p(1, 0, 0x10000)), (va, p(1, 0x4000, 0x6000))];
        assert_eq!(aliased(phys, &three), 0x4000, "clipped to the range");
    }

    /// One section of four pages, shown whole at one address and its second page again at
    /// another: G over the first two pages, C→G hot over the last two, then the last page
    /// made cold after [`STABLE_EPOCHS`] submissions.
    fn world() -> (ClassBook, AddressSpace) {
        let mut a = AddressSpace::new();
        a.section_created(1, 0x4000).unwrap();
        a.map_view(Span::new(0x10_0000, 0x10_4000), 1, 0, Protection::READ_WRITE).unwrap();
        a.map_view(Span::new(0x20_0000, 0x20_1000), 1, 0x1000, Protection::READ).unwrap();
        let mut b = ClassBook::new();
        b.set(p(1, 0, 0x2000), Class::G, Cause::Allocated).unwrap();
        b.set(p(1, 0x2000, 0x4000), Class::HotCtoG, Cause::Allocated).unwrap();
        for _ in 0..STABLE_EPOCHS {
            b.advance();
        }
        b.set(p(1, 0x3000, 0x4000), Class::ColdCtoG, Cause::Quiet).unwrap();
        (b, a)
    }

    #[test]
    fn the_census_counts_bytes_aliases_and_stable_bytes_by_class() {
        let (book, space) = world();
        let c = take(&book, &space);
        assert_eq!(c.epoch, STABLE_EPOCHS);
        assert_eq!(
            *c.of(Class::G),
            ClassCensus { bytes: 0x2000, ranges: 1, aliased: 0x1000, stable: 0x2000, stable_unaliased: 0x1000 }
        );
        assert_eq!(
            *c.of(Class::HotCtoG),
            ClassCensus { bytes: 0x1000, ranges: 1, aliased: 0, stable: 0x1000, stable_unaliased: 0x1000 }
        );
        assert_eq!(
            *c.of(Class::ColdCtoG),
            ClassCensus { bytes: 0x1000, ranges: 1, ..ClassCensus::default() },
            "not stable yet"
        );
        assert_eq!(c.upload_heap(), 0x1000);
        assert_eq!(c.card_pools(), 0x2000);
        assert_eq!(c.transitions, book.transitions().len() as u64);
    }

    #[test]
    fn the_line_names_classes_with_bytes_and_counts_since_the_last() {
        let (book, space) = world();
        let c = take(&book, &space);
        let line = c.line(&Census::default());
        assert!(line.starts_with("epoch 1000 (+1000), class changes +"), "{line}");
        assert!(line.contains("upload heap could take 1 MiB, card pools 1 MiB"), "{line}");
        assert!(line.contains("; G: 1 MiB in 1 ranges, aliased 1, stable 1 (unaliased 1)"), "{line}");
        assert!(line.contains("; CtoG cold: 1 MiB in 1 ranges, aliased 0, stable 0"), "{line}");
        assert!(!line.contains("GtoC"), "a class with nothing is left out: {line}");
        let again = c.line(&c);
        assert!(again.starts_with("epoch 1000 (+0), class changes +0,"), "{again}");
    }
}
