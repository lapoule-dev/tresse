//! Forward error correction of interactive flows (ADR 0018), I/O-free.
//!
//! A sliding-window random linear code over GF(256), systematic: the
//! sender sends its frames as they are, and now and then a **repair**: a
//! random linear combination of the last `span` frames it sent. The
//! receiver keeps the frames it got and the repairs; a repair whose window
//! misses one frame gives that frame back at once, and several repairs
//! together give back as many missing frames as there are independent
//! repairs (Gaussian elimination). The code knows nothing of what it
//! carries: it codes the relay frames as bytes, so it serves calls, video,
//! games or any other flow alike, encrypted end to end or not.
//!
//! - [`Encoder`] keeps the last `W` frames (`S` bytes at most each) and
//!   writes repairs; the rate of repairs and the span they cover follow
//!   [`Encoder::adapt`], fed with what the receiver reports.
//! - [`Decoder`] keeps a window of `W` frames and `R` repairs, gives back
//!   recovered frames, tells duplicates apart, and measures the loss seen
//!   before repair, for the report that steers the sender.
//!
//! A repair body is `[first u16][count u8][index u8][coded bytes]`; its
//! coefficients come from `(first, index, position)` through a hash, so
//! they need not be sent. Each frame is coded as `[length u16][bytes]`,
//! padded with zeros to the longest of the window. A frame longer than
//! `S - 2` bytes is coded as an empty one by both ends: it crosses
//! unprotected, and the window goes on around it.
//!
//! Embeddable like the core (ADR 0003): fixed capacities, no `alloc`, no
//! floating point, no panicking path.

/// Repairs per frame are counted in 1/[`RATE_ONE`].
pub const RATE_ONE: u32 = 1024;
/// Fewest repairs per frame: 1 in 16, so a loss is noticed and repaired
/// before it is measured.
pub const RATE_MIN: u32 = RATE_ONE / 16;
/// Most repairs per frame: one per two frames. Beyond, the losses are
/// more than a code should hide, and the repairs would crowd the link.
pub const RATE_MAX: u32 = RATE_ONE / 2;
/// Bytes of a repair body before the coded bytes.
pub const REPAIR_HEADER: usize = 4;
/// Repairs one frame may trigger at once.
const MAX_DUE: u32 = 4;

const fn tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    // Compile-time loop over fixed bounds: an index out of range would
    // fail the build, not run.
    #[allow(clippy::indexing_slicing)]
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11d;
        }
        i += 1;
    }
    (exp, log)
}

const TABLES: ([u8; 512], [u8; 256]) = tables();
const EXP: [u8; 512] = TABLES.0;
const LOG: [u8; 256] = TABLES.1;

fn log(a: u8) -> usize {
    usize::from(LOG.get(usize::from(a)).copied().unwrap_or(0))
}

fn exp(i: usize) -> u8 {
    EXP.get(i).copied().unwrap_or(0)
}

/// Product in GF(256).
pub fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        exp(log(a) + log(b))
    }
}

/// Inverse in GF(256); 0 has none and gives 0.
pub fn inv(a: u8) -> u8 {
    if a == 0 { 0 } else { exp(255 - log(a)) }
}

/// `dst += c × src`, byte by byte, over the shorter of the two.
fn mul_add(dst: &mut [u8], src: &[u8], c: u8) {
    if c == 0 {
        return;
    }
    let lc = log(c);
    for (d, &s) in dst.iter_mut().zip(src) {
        if s != 0 {
            *d ^= exp(log(s) + lc);
        }
    }
}

/// `dst = c × dst`.
fn scale(dst: &mut [u8], c: u8) {
    if c == 1 {
        return;
    }
    for d in dst.iter_mut() {
        *d = mul(*d, c);
    }
}

/// Coefficient of the frame at `position` in repair `index` of the window
/// starting at `first`: never 0.
fn coef(first: u16, index: u8, position: u16) -> u8 {
    let mut x = (u32::from(first) << 16) ^ (u32::from(index) << 8) ^ u32::from(position);
    x = x.wrapping_mul(0x9e37_79b1);
    x ^= x >> 15;
    x = x.wrapping_mul(0x85eb_ca77);
    x ^= x >> 13;
    match (x >> 24) as u8 {
        0 => 1,
        c => c,
    }
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

/// Frames a repair covers: the whole window `w` (at most 255). The more
/// repairs cover a frame, the longer the burst they give back; the window
/// bounds the decoding work and how late a frame can come back.
const fn span_for(w: usize) -> u16 {
    if w > 255 { 255 } else { w as u16 }
}

/// What a receiver measured before repair, sent back to steer the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Report {
    /// Frames missing before repair, per thousand expected.
    pub loss_permille: u16,
    /// Longest run of consecutive frames missing before repair.
    pub burst: u8,
}

impl Report {
    pub const LEN: usize = 3;

    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let [a, b] = self.loss_permille.to_be_bytes();
        let dst = out.get_mut(..Self::LEN)?;
        dst.copy_from_slice(&[a, b, self.burst]);
        Some(Self::LEN)
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        Some(Self {
            loss_permille: be16(b, 0)?.min(1000),
            burst: *b.get(2)?,
        })
    }
}

/// Sending side: keeps the last `W` frames of at most `S - 2` bytes.
#[derive(Debug, Clone)]
pub struct Encoder<const W: usize, const S: usize> {
    syms: [[u8; S]; W],
    lens: [u16; W],
    /// Sequence number expected next.
    next: u16,
    /// Consecutive frames held, ending at `next - 1`.
    held: u16,
    index: u8,
    credit: u32,
    rate: u32,
    span: u16,
    /// Loss (per thousand) and burst the rate follows: a larger report is
    /// taken at once, a smaller one an eighth of the way.
    loss: u16,
    burst: u8,
}

/// Loss assumed before the first report, per thousand: a flow is
/// protected for a mobile link until the receiver says better.
pub const INITIAL_LOSS: u16 = 50;
/// Burst assumed before the first report.
const INITIAL_BURST: u8 = 4;

/// Repairs per frame for a loss, per thousand: twice the loss, so
/// independent repairs outnumber the frames lost, plus the floor.
const fn rate_for(loss: u16) -> u32 {
    let loss = if loss > 1000 { 1000 } else { loss as u32 };
    let r = loss * 2 * RATE_ONE / 1000 + RATE_MIN;
    if r > RATE_MAX { RATE_MAX } else { r }
}

impl<const W: usize, const S: usize> Default for Encoder<W, S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const W: usize, const S: usize> Encoder<W, S> {
    pub const fn new() -> Self {
        Self {
            syms: [[0; S]; W],
            lens: [0; W],
            next: 0,
            held: 0,
            index: 0,
            credit: 0,
            rate: rate_for(INITIAL_LOSS),
            span: span_for(W),
            loss: INITIAL_LOSS,
            burst: INITIAL_BURST,
        }
    }

    /// Repairs per frame, in 1/[`RATE_ONE`].
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Frames a repair covers.
    pub fn span(&self) -> u16 {
        self.span
    }

    /// Follow what the receiver reports: repairs at about twice the loss
    /// it saw, within [`RATE_MIN`]..=[`RATE_MAX`]; see [`span_for`] for
    /// the span. Mobile losses come in bouts: a worse report is followed
    /// at once, a better one slowly, so a quiet moment does not leave the
    /// next bout unprotected.
    pub fn adapt(&mut self, r: Report) {
        let new = r.loss_permille.min(1000);
        self.loss = if new >= self.loss {
            new
        } else {
            self.loss - (self.loss - new).div_ceil(8)
        };
        self.burst = if r.burst >= self.burst {
            r.burst
        } else {
            self.burst - (self.burst - r.burst).div_ceil(8)
        };
        // A burst of `b` frames needs `b` repairs after it, and a few more
        // for those lost with it, within the window.
        let w = span_for(W).max(1) as u32;
        let burst = (u32::from(self.burst) + 2) * RATE_ONE / w;
        self.rate = rate_for(self.loss).max(burst).min(RATE_MAX);
    }

    /// Keep frame `seq`; returns how many repairs to send after it. A
    /// frame that does not fit is not protected and restarts the window.
    pub fn push(&mut self, seq: u16, frame: &[u8]) -> u32 {
        if seq != self.next {
            self.held = 0;
        }
        self.next = seq.wrapping_add(1);
        let slot = usize::from(seq) % W.max(1);
        let (Some(sym), Some(len)) = (self.syms.get_mut(slot), self.lens.get_mut(slot)) else {
            return 0;
        };
        let frame = if frame.len() + 2 <= S { frame } else { &[] };
        let n = u16::try_from(frame.len()).unwrap_or(0);
        let (head, body) = sym.split_at_mut(2.min(S));
        if let Some(h) = head.get_mut(..2) {
            h.copy_from_slice(&n.to_be_bytes());
        }
        if let Some(dst) = body.get_mut(..frame.len()) {
            dst.copy_from_slice(frame);
        }
        *len = u16::try_from((frame.len() + 2).min(S)).unwrap_or(0);
        let w = u16::try_from(W).unwrap_or(u16::MAX);
        self.held = self.held.saturating_add(1).min(w);
        self.credit += self.rate;
        let due = (self.credit / RATE_ONE).min(MAX_DUE);
        self.credit %= RATE_ONE;
        due
    }

    /// Write a repair of the last frames into `out`; returns its length.
    /// `None` without frames held or room in `out`.
    pub fn repair(&mut self, out: &mut [u8]) -> Option<usize> {
        let count = self.span.min(self.held).min(255);
        if count == 0 {
            return None;
        }
        let first = self.next.wrapping_sub(count);
        let len = (0..count)
            .filter_map(|j| {
                self.lens
                    .get(usize::from(first.wrapping_add(j)) % W.max(1))
                    .copied()
            })
            .max()
            .map_or(0, usize::from);
        let body = out.get_mut(..REPAIR_HEADER + len)?;
        let (head, coded) = body.split_at_mut(REPAIR_HEADER);
        let [f0, f1] = first.to_be_bytes();
        head.copy_from_slice(&[f0, f1, count as u8, self.index]);
        coded.fill(0);
        for j in 0..count {
            let slot = usize::from(first.wrapping_add(j)) % W.max(1);
            let (Some(sym), Some(&l)) = (self.syms.get(slot), self.lens.get(slot)) else {
                continue;
            };
            mul_add(
                coded,
                sym.get(..usize::from(l)).unwrap_or(&[]),
                coef(first, self.index, j),
            );
        }
        self.index = self.index.wrapping_add(1);
        Some(REPAIR_HEADER + len)
    }
}

/// Counters of a decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DecoderStats {
    /// Frames received.
    pub received: u64,
    /// Repairs received.
    pub repairs: u64,
    /// Frames given back by repairs.
    pub recovered: u64,
    /// Frames still missing when they left the window.
    pub lost: u64,
    /// Copies of frames already held (late arrivals of recovered frames).
    pub duplicates: u64,
}

#[derive(Debug, Clone)]
struct Row<const W: usize, const S: usize> {
    live: bool,
    coefs: [u8; W],
    data: [u8; S],
    len: usize,
}

/// Receiving side: a window of `W` frames of at most `S - 2` bytes and up
/// to `R` repairs.
#[derive(Debug, Clone)]
pub struct Decoder<const W: usize, const S: usize, const R: usize> {
    syms: [[u8; S]; W],
    lens: [u16; W],
    seqs: [u16; W],
    /// Held: received or recovered.
    have: [bool; W],
    /// Received as sent, not recovered.
    natural: [bool; W],
    /// Inside the window since the first frame seen.
    expected: [bool; W],
    /// Recovered and not yet taken.
    fresh: [bool; W],
    high: Option<u16>,
    rows: [Row<W, S>; R],
    stats: DecoderStats,
    // Loss before repair since the last report.
    period_expected: u32,
    period_missing: u32,
    run: u8,
    burst: u8,
}

impl<const W: usize, const S: usize, const R: usize> Default for Decoder<W, S, R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const W: usize, const S: usize, const R: usize> Decoder<W, S, R> {
    pub const fn new() -> Self {
        const fn row<const W: usize, const S: usize>() -> Row<W, S> {
            Row {
                live: false,
                coefs: [0; W],
                data: [0; S],
                len: 0,
            }
        }
        Self {
            syms: [[0; S]; W],
            lens: [0; W],
            seqs: [0; W],
            have: [false; W],
            natural: [false; W],
            expected: [false; W],
            fresh: [false; W],
            high: None,
            rows: [const { row::<W, S>() }; R],
            stats: DecoderStats {
                received: 0,
                repairs: 0,
                recovered: 0,
                lost: 0,
                duplicates: 0,
            },
            period_expected: 0,
            period_missing: 0,
            run: 0,
            burst: 0,
        }
    }

    pub fn stats(&self) -> DecoderStats {
        self.stats
    }

    fn slot(seq: u16) -> usize {
        usize::from(seq) % W.max(1)
    }

    fn w16() -> u16 {
        u16::try_from(W).unwrap_or(u16::MAX)
    }

    /// Whether `seq` is inside the window (not older than `W` frames
    /// before the highest seen). Before any frame, nothing is.
    fn in_window(&self, seq: u16) -> bool {
        self.high
            .is_some_and(|h| h.wrapping_sub(seq) < Self::w16() && (h.wrapping_sub(seq) as i16) >= 0)
    }

    /// Move the window so it ends at `seq` if `seq` is newer.
    fn advance(&mut self, seq: u16) {
        let from = match self.high {
            None => {
                self.high = Some(seq);
                self.open_slot(seq);
                return;
            }
            Some(h) if (seq.wrapping_sub(h) as i16) <= 0 => return,
            Some(h) => h,
        };
        let steps = seq.wrapping_sub(from).min(Self::w16());
        for k in 0..steps {
            // The newest `steps` sequence numbers, oldest first.
            let s = seq.wrapping_sub(steps - 1 - k);
            self.open_slot(s);
        }
        self.high = Some(seq);
    }

    /// Give slot of `s` to `s`: the frame it held leaves the window.
    fn open_slot(&mut self, s: u16) {
        let i = Self::slot(s);
        self.leave(i);
        if Self::lag() > 0 {
            self.judge(s.wrapping_sub(Self::lag()));
        }
        for r in self.rows.iter_mut() {
            if r.live && r.coefs.get(i).is_some_and(|&c| c != 0) {
                // Its unknown left the window.
                r.live = false;
            }
        }
        if let Some(x) = self.seqs.get_mut(i) {
            *x = s;
        }
        for flags in [&mut self.have, &mut self.natural, &mut self.fresh] {
            if let Some(f) = flags.get_mut(i) {
                *f = false;
            }
        }
        if let Some(e) = self.expected.get_mut(i) {
            *e = true;
        }
    }

    /// Account for the frame of slot `i` leaving the window.
    fn leave(&mut self, i: usize) {
        if !self.expected.get(i).copied().unwrap_or(false) {
            return;
        }
        let have = self.have.get(i).copied().unwrap_or(false);
        let natural = self.natural.get(i).copied().unwrap_or(false);
        if !have && !natural {
            self.stats.lost += 1;
        }
    }

    /// Frames after the highest seen before a missing one counts as lost
    /// for the report: past the reordering between paths, well before the
    /// frame leaves the window, so the report comes early.
    fn lag() -> u16 {
        (Self::w16() / 2).min(16)
    }

    /// Account for frame `s` in the report, once [`Self::lag`] frames
    /// came after it.
    fn judge(&mut self, s: u16) {
        let i = Self::slot(s);
        if !self.expected.get(i).copied().unwrap_or(false) || self.seqs.get(i).copied() != Some(s) {
            return;
        }
        let natural = self.natural.get(i).copied().unwrap_or(false);
        self.period_expected = self.period_expected.saturating_add(1);
        if natural {
            self.run = 0;
        } else {
            self.period_missing = self.period_missing.saturating_add(1);
            self.run = self.run.saturating_add(1);
            self.burst = self.burst.max(self.run);
        }
    }

    /// A frame arrived. Returns whether it is new: `false` for a copy of a
    /// frame already held (recovered earlier), to be dropped. Frames older
    /// than the window pass, unknown to the decoder.
    pub fn on_frame(&mut self, seq: u16, frame: &[u8]) -> bool {
        self.stats.received += 1;
        self.advance(seq);
        if !self.in_window(seq) {
            return true;
        }
        let i = Self::slot(seq);
        if self.have.get(i).copied().unwrap_or(false) {
            if let Some(n) = self.natural.get_mut(i) {
                *n = true;
            }
            // Held as the empty frame that stood for one too large to
            // code: solving gave nothing back, so this one is new.
            let empty = self.lens.get(i).is_some_and(|&l| l <= 2);
            if empty && !frame.is_empty() {
                return true;
            }
            self.stats.duplicates += 1;
            return false;
        }
        if let Some(n) = self.natural.get_mut(i) {
            *n = true;
        }
        self.store(i, frame);
        self.solve(false);
        true
    }

    fn store(&mut self, i: usize, frame: &[u8]) {
        // Too large to code: the empty frame, as the encoder coded it.
        let frame = if frame.len() + 2 <= S { frame } else { &[] };
        let total = (frame.len() + 2).min(S);
        let (Some(sym), Some(len), Some(have)) = (
            self.syms.get_mut(i),
            self.lens.get_mut(i),
            self.have.get_mut(i),
        ) else {
            return;
        };
        let n = u16::try_from(frame.len()).unwrap_or(0);
        let (head, body) = sym.split_at_mut(2.min(S));
        if let Some(h) = head.get_mut(..2) {
            h.copy_from_slice(&n.to_be_bytes());
        }
        if let Some(dst) = body.get_mut(..frame.len()) {
            dst.copy_from_slice(frame);
        }
        if let Some(rest) = body.get_mut(frame.len()..) {
            rest.fill(0);
        }
        *len = u16::try_from(total).unwrap_or(0);
        *have = true;
    }

    /// A repair body arrived (see the module documentation).
    pub fn on_repair(&mut self, body: &[u8]) {
        self.stats.repairs += 1;
        let (Some(first), Some(&count), Some(&index)) = (be16(body, 0), body.get(2), body.get(3))
        else {
            return;
        };
        let coded = body.get(REPAIR_HEADER..).unwrap_or(&[]);
        let count = u16::from(count);
        if count == 0 || usize::from(count) > W || coded.len() > S {
            return;
        }
        let last = first.wrapping_add(count - 1);
        self.advance(last);
        if !self.in_window(first) {
            return;
        }
        // A free row, or the oldest one replaced: rows are used in turn.
        let Some(k) = self
            .rows
            .iter()
            .position(|r| !r.live)
            .or_else(|| self.rows.len().checked_sub(1))
        else {
            return;
        };
        if self.rows.iter().all(|r| r.live) {
            self.rows.rotate_left(1);
        }
        let Some(row) = self.rows.get_mut(k) else {
            return;
        };
        row.coefs.fill(0);
        row.data.fill(0);
        if let Some(d) = row.data.get_mut(..coded.len()) {
            d.copy_from_slice(coded);
        }
        row.len = coded.len();
        for j in 0..count {
            if let Some(c) = row.coefs.get_mut(Self::slot(first.wrapping_add(j))) {
                *c = coef(first, index, j);
            }
        }
        row.live = true;
        self.solve(true);
    }

    /// Remove known frames from the repairs, and take the frames a repair
    /// gives alone. With `full` (a new repair), also eliminate across
    /// repairs: a frame arriving only removes unknowns, which reduction
    /// and single unknowns are enough to follow, and keeps the cost of a
    /// frame low.
    fn solve(&mut self, full: bool) {
        loop {
            self.reduce();
            if self.take_singletons() {
                continue;
            }
            if !full || !self.eliminate() {
                return;
            }
        }
    }

    /// Subtract the frames held from every repair.
    fn reduce(&mut self) {
        for r in self.rows.iter_mut().filter(|r| r.live) {
            for i in 0..W {
                let c = r.coefs.get(i).copied().unwrap_or(0);
                if c == 0 || !self.have.get(i).copied().unwrap_or(false) {
                    continue;
                }
                let l = usize::from(self.lens.get(i).copied().unwrap_or(0));
                let sym = self.syms.get(i).and_then(|s| s.get(..l)).unwrap_or(&[]);
                mul_add(&mut r.data, sym, c);
                if let Some(x) = r.coefs.get_mut(i) {
                    *x = 0;
                }
            }
            if r.coefs.iter().all(|&c| c == 0) {
                r.live = false;
            }
        }
    }

    /// A repair left with one unknown is that frame. Returns whether one
    /// was recovered.
    fn take_singletons(&mut self) -> bool {
        let mut any = false;
        for k in 0..R {
            let Some(r) = self.rows.get_mut(k) else {
                continue;
            };
            if !r.live {
                continue;
            }
            let mut nz = r.coefs.iter().enumerate().filter(|(_, c)| **c != 0);
            let (Some((i, &c)), None) = (nz.next(), nz.next()) else {
                continue;
            };
            r.live = false;
            let len = r.len;
            let Some(data) = r.data.get_mut(..len) else {
                continue;
            };
            scale(data, inv(c));
            let n = usize::from(be16(data, 0).unwrap_or(u16::MAX));
            let Some(frame) = data.get(2..2 + n) else {
                // Not a frame: a repair that does not match what was
                // held (should not happen); ignored.
                continue;
            };
            let (Some(sym), Some(l)) = (self.syms.get_mut(i), self.lens.get_mut(i)) else {
                continue;
            };
            let (head, body) = sym.split_at_mut(2);
            head.copy_from_slice(&u16::try_from(n).unwrap_or(0).to_be_bytes());
            if let Some(dst) = body.get_mut(..n) {
                dst.copy_from_slice(frame);
            }
            if let Some(rest) = body.get_mut(n..) {
                rest.fill(0);
            }
            *l = u16::try_from(n + 2).unwrap_or(u16::MAX);
            if let Some(f) = self.have.get_mut(i) {
                *f = true;
            }
            // An empty frame stood for one too large to code: nothing to
            // give back.
            if n > 0 {
                if let Some(f) = self.fresh.get_mut(i) {
                    *f = true;
                }
                self.stats.recovered += 1;
            }
            any = true;
        }
        any
    }

    /// One round of Gauss-Jordan elimination over the unknowns. Returns
    /// whether it left some repair with a single unknown.
    fn eliminate(&mut self) -> bool {
        let mut pivoted = [false; R];
        for col in 0..W {
            let Some(p) = (0..R).find(|&k| {
                !pivoted.get(k).copied().unwrap_or(true)
                    && self
                        .rows
                        .get(k)
                        .is_some_and(|r| r.live && r.coefs.get(col).is_some_and(|&c| c != 0))
            }) else {
                continue;
            };
            if let Some(x) = pivoted.get_mut(p) {
                *x = true;
            }
            // Normalise the pivot row, then clear the column elsewhere.
            let Some(pr) = self.rows.get_mut(p) else {
                continue;
            };
            let c = inv(pr.coefs.get(col).copied().unwrap_or(1));
            scale(&mut pr.coefs, c);
            let len = pr.len;
            scale(pr.data.get_mut(..len).unwrap_or(&mut []), c);
            let (pc, pd, plen) = (pr.coefs, pr.data, pr.len);
            for k in (0..R).filter(|&k| k != p) {
                let Some(r) = self.rows.get_mut(k) else {
                    continue;
                };
                let f = r.coefs.get(col).copied().unwrap_or(0);
                if !r.live || f == 0 {
                    continue;
                }
                mul_add(&mut r.coefs, &pc, f);
                mul_add(&mut r.data, pd.get(..plen).unwrap_or(&[]), f);
                r.len = r.len.max(plen);
                if r.coefs.iter().all(|&c| c == 0) {
                    // Dependent on the others: no information left.
                    r.live = false;
                }
            }
        }
        self.rows
            .iter()
            .any(|r| r.live && r.coefs.iter().filter(|&&c| c != 0).count() == 1)
    }

    /// A frame recovered since the last call, oldest first: its sequence
    /// number and length, written into `out`.
    pub fn poll(&mut self, out: &mut [u8]) -> Option<(u16, usize)> {
        let h = self.high?;
        for k in (0..Self::w16()).rev() {
            let seq = h.wrapping_sub(k);
            let i = Self::slot(seq);
            if !self.fresh.get(i).copied().unwrap_or(false) {
                continue;
            }
            if let Some(f) = self.fresh.get_mut(i) {
                *f = false;
            }
            let l = usize::from(self.lens.get(i).copied().unwrap_or(0));
            let frame = self.syms.get(i).and_then(|s| s.get(2..l))?;
            let dst = out.get_mut(..frame.len())?;
            dst.copy_from_slice(frame);
            return Some((seq, frame.len()));
        }
        None
    }

    /// Loss before repair since the previous report, once `min_frames`
    /// frames have left the window; resets the period.
    pub fn report(&mut self, min_frames: u32) -> Option<Report> {
        if self.period_expected < min_frames.max(1) {
            return None;
        }
        let loss = u64::from(self.period_missing) * 1000 / u64::from(self.period_expected);
        let r = Report {
            loss_permille: u16::try_from(loss).unwrap_or(1000),
            burst: self.burst,
        };
        self.period_expected = 0;
        self.period_missing = 0;
        self.burst = self.run;
        Some(r)
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    extern crate std;
    use super::*;
    use proptest::prelude::*;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn field_arithmetic() {
        for a in 1..=255u8 {
            assert_eq!(mul(a, inv(a)), 1, "{a}");
            assert_eq!(mul(a, 1), a);
            assert_eq!(mul(a, 0), 0);
        }
        assert_eq!(mul(2, 0x80), 0x1d);
    }

    fn frame(seq: u16, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (seq as usize * 31 + i * 7) as u8)
            .collect()
    }

    type Enc = Encoder<32, 128>;
    type Dec = Decoder<64, 128, 16>;

    /// Send `n` frames; `lost(seq)` and `lost_repair(i)` say what the link
    /// drops. Returns the frames the receiver ends up with, and stats.
    fn run(
        n: u16,
        enc: &mut Enc,
        lost: impl Fn(u16) -> bool,
        lost_repair: impl Fn(usize) -> bool,
    ) -> (Vec<Option<Vec<u8>>>, DecoderStats) {
        let mut dec = Dec::new();
        let mut got = vec![None; usize::from(n)];
        let mut repairs = 0;
        let mut buf = [0u8; 256];
        for seq in 0..n {
            let f = frame(seq, 20 + usize::from(seq % 90));
            let due = enc.push(seq, &f);
            if !lost(seq) {
                assert!(dec.on_frame(seq, &f));
                got[usize::from(seq)] = Some(f.clone());
            }
            for _ in 0..due {
                let l = enc.repair(&mut buf).unwrap();
                if !lost_repair(repairs) {
                    dec.on_repair(&buf[..l]);
                }
                repairs += 1;
            }
            while let Some((s, l)) = dec.poll(&mut buf) {
                assert!(got[usize::from(s)].is_none(), "recovered twice: {s}");
                assert_eq!(&buf[..l], &frame(s, l)[..], "frame {s} recovered wrong");
                got[usize::from(s)] = Some(buf[..l].to_vec());
            }
        }
        (got, dec.stats())
    }

    #[test]
    fn a_lone_loss_comes_back_from_the_next_repair() {
        let mut enc = Enc::new();
        enc.adapt(Report {
            loss_permille: 100,
            burst: 1,
        });
        let (got, st) = run(400, &mut enc, |s| s % 50 == 7, |_| false);
        assert!(got.iter().all(Option::is_some), "{st:?}");
        assert_eq!(st.recovered, 8);
    }

    #[test]
    fn a_burst_comes_back_from_several_repairs() {
        let mut enc = Enc::new();
        enc.adapt(Report {
            loss_permille: 250,
            burst: 6,
        });
        // 6 frames in a row lost, twice.
        let (got, st) = run(
            300,
            &mut enc,
            |s| (100..106).contains(&s) || (200..206).contains(&s),
            |_| false,
        );
        assert!(got.iter().all(Option::is_some), "{st:?}");
        assert_eq!(st.recovered, 12);
    }

    #[test]
    fn duplicates_of_recovered_frames_are_flagged() {
        let mut enc = Enc::new();
        enc.adapt(Report {
            loss_permille: 500,
            burst: 1,
        });
        let mut dec = Dec::new();
        let mut buf = [0u8; 256];
        let late = frame(3, 40);
        for seq in 0..10u16 {
            let f = frame(seq, 40);
            let due = enc.push(seq, &f);
            if seq != 3 {
                dec.on_frame(seq, &f);
            }
            for _ in 0..due {
                let l = enc.repair(&mut buf).unwrap();
                dec.on_repair(&buf[..l]);
            }
        }
        assert_eq!(dec.poll(&mut buf), Some((3, 40)));
        assert!(!dec.on_frame(3, &late), "late copy not flagged");
        assert_eq!(dec.stats().duplicates, 1);
    }

    #[test]
    fn the_report_measures_loss_before_repair() {
        let mut enc = Enc::new();
        enc.adapt(Report {
            loss_permille: 300,
            burst: 3,
        });
        let mut dec = Dec::new();
        let mut buf = [0u8; 256];
        for seq in 0..1000u16 {
            let f = frame(seq, 30);
            let due = enc.push(seq, &f);
            if seq % 10 != 0 {
                dec.on_frame(seq, &f);
            }
            for _ in 0..due {
                let l = enc.repair(&mut buf).unwrap();
                dec.on_repair(&buf[..l]);
            }
            while dec.poll(&mut buf).is_some() {}
        }
        let r = dec.report(100).unwrap();
        assert!((95..=105).contains(&r.loss_permille), "{r:?}");
        assert_eq!(r.burst, 1);
        // From a worse estimate (300: the most repairs), a better report
        // is followed an eighth of the way, still at the most; a fresh
        // encoder takes it at once.
        assert_eq!(enc.rate(), RATE_MAX);
        enc.adapt(r);
        assert_eq!(enc.rate(), RATE_MAX);
        let mut fresh = Enc::new();
        fresh.adapt(r);
        assert!(
            fresh.rate() > RATE_MIN && fresh.rate() < RATE_ONE / 3,
            "{}",
            fresh.rate()
        );
        // A worse one at once.
        fresh.adapt(Report {
            loss_permille: 400,
            burst: 2,
        });
        assert_eq!(fresh.rate(), rate_for(400));
    }

    #[test]
    fn frames_too_large_to_code_leave_the_rest_protected() {
        let mut enc = Enc::new();
        enc.adapt(Report {
            loss_permille: 500,
            burst: 2,
        });
        let big = |s: u16| s % 5 == 2;
        let body = |s: u16| if big(s) { frame(s, 200) } else { frame(s, 40) };
        let mut dec = Dec::new();
        let mut buf = [0u8; 256];
        let mut back = Vec::new();
        for seq in 0..100u16 {
            let f = body(seq);
            let due = enc.push(seq, &f);
            // Every frame ending in 4 is lost, and one large one.
            if seq % 10 != 4 && seq != 52 {
                dec.on_frame(seq, &f);
            }
            for _ in 0..due {
                let l = enc.repair(&mut buf).unwrap();
                dec.on_repair(&buf[..l]);
            }
            while let Some((s, l)) = dec.poll(&mut buf) {
                assert_eq!(&buf[..l], &body(s)[..]);
                back.push(s);
            }
        }
        back.sort_unstable();
        let want: Vec<u16> = (0..100).filter(|s| s % 10 == 4).collect();
        assert_eq!(back, want, "{:?}", dec.stats());
    }

    #[test]
    fn a_frame_too_large_to_code_is_new_after_solving_found_it_empty() {
        let mut enc = Enc::new();
        enc.adapt(Report {
            loss_permille: 500,
            burst: 2,
        });
        let mut dec = Dec::new();
        let mut buf = [0u8; 256];
        let big = frame(1, 200);
        // Frame 1 is late (another path): repairs solve it, as the empty
        // frame the encoder coded, before it arrives.
        for seq in 0..4u16 {
            let f = if seq == 1 {
                big.clone()
            } else {
                frame(seq, 40)
            };
            let due = enc.push(seq, &f);
            if seq != 1 {
                assert!(dec.on_frame(seq, &f));
            }
            for _ in 0..due {
                let l = enc.repair(&mut buf).unwrap();
                dec.on_repair(&buf[..l]);
            }
        }
        assert!(dec.poll(&mut buf).is_none(), "nothing to give back");
        assert!(dec.have[Dec::slot(1)], "solved as empty");
        assert!(dec.on_frame(1, &big), "{:?}", dec.stats());
        assert!(!dec.on_frame(2, &frame(2, 40)));
    }

    #[test]
    fn report_round_trip() {
        let r = Report {
            loss_permille: 123,
            burst: 9,
        };
        let mut b = [0u8; 3];
        r.encode(&mut b).unwrap();
        assert_eq!(Report::decode(&b), Some(r));
    }

    /// One link with losses of a mobile network (Gilbert-Elliott):
    /// `random` per thousand, and bursts starting `burst` per thousand
    /// that last 3 packets on average, frames and repairs alike; the
    /// sender follows the receiver's reports. Returns (frames lost on the
    /// link, lost for good, repairs per hundred frames).
    fn mobile(random: u64, burst: u64, frames: u16) -> (u32, u32, u32) {
        let mut enc = Encoder::<64, 1400>::new();
        let mut dec = Decoder::<128, 1400, 16>::new();
        let mut rng = 0x1234_5678u64;
        let mut bad = false;
        let mut lose = move || {
            let mut roll = || {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng % 1000
            };
            if bad {
                bad = roll() >= 300;
                true
            } else if roll() < burst {
                bad = true;
                true
            } else {
                roll() < random
            }
        };
        let mut buf = [0u8; 1500];
        let (mut lost, mut back, mut repairs) = (0u32, 0u32, 0u32);
        for seq in 0..frames {
            let f = [seq as u8; 1000];
            let due = enc.push(seq, &f);
            if lose() {
                lost += 1;
            } else {
                dec.on_frame(seq, &f);
            }
            for _ in 0..due {
                let l = enc.repair(&mut buf).unwrap();
                repairs += 1;
                if !lose() {
                    dec.on_repair(&buf[..l]);
                }
            }
            while dec.poll(&mut buf).is_some() {
                back += 1;
            }
            if let Some(r) = dec.report(64) {
                enc.adapt(r);
            }
        }
        (lost, lost - back, repairs * 100 / u32::from(frames))
    }

    #[test]
    fn random_losses_come_back_at_an_overhead_that_follows_them() {
        for (random, max_overhead) in [(0, 10), (50, 25), (100, 40)] {
            let (lost, left, overhead) = mobile(random, 0, 10_000);
            std::println!("random {random}: lost {lost}, left {left}, overhead {overhead}%");
            assert_eq!(left, 0, "random {random}");
            assert!(overhead <= max_overhead, "random {random}: {overhead}%");
        }
    }

    #[test]
    fn bursts_on_one_link_come_back_in_part() {
        // One link alone: bursts longer than the repairs a window holds
        // are lost in part; spread over paths, they are cut short.
        let (lost, left, overhead) = mobile(50, 10, 10_000);
        std::println!("random 50 burst 10: lost {lost}, left {left}, overhead {overhead}%");
        assert!(left * 4 < lost, "{left} of {lost} left");
    }

    proptest! {
        /// Whatever is lost, nothing is ever recovered wrong or twice
        /// (checked in `run`), and with repairs at twice the loss rate
        /// (up to the most, one per two frames) nearly everything comes
        /// back.
        #[test]
        fn recovered_frames_are_exact(
            seed in any::<u64>(),
            loss in 0u16..200,
        ) {
            let mut enc = Enc::new();
            enc.adapt(Report { loss_permille: loss, burst: 2 });
            let h = |x: u64| (x.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) % 1000;
            let (got, st) = run(
                600,
                &mut enc,
                |s| h(seed ^ u64::from(s)) < u64::from(loss),
                |i| h(seed.rotate_left(17) ^ i as u64) < u64::from(loss),
            );
            let missing = got.iter().filter(|g| g.is_none()).count();
            // Random losses come in clusters a repair rate of twice the
            // mean cannot always cover; most come back.
            prop_assert!(
                st.recovered as usize >= (st.recovered as usize + missing) * 3 / 4,
                "{st:?} missing {missing}"
            );
        }
    }
}
