//! Phase B: waveforms.
//!
//! Every net's wave is its value before the window and its transitions,
//! each with a window [earliest, latest], its values before and after and
//! whether it's clean (one change at most) or may glitch. An output's
//! transitions come from its inputs' through its arcs: inputs whose windows
//! at the output overlap race, and the output may glitch unless a term
//! holds it (Atmel's rule, RFC 0048 4). A register's transitions come from
//! its clock pin's edges, with the values phase A found at them. Each
//! transition's earliest and latest times are nodes of a tree of causes
//! back to the reference clock's edges: the paths, and what common path
//! pessimism removal compares.

use crate::Error;
use crate::design::{Arc, Delay, Design, Kind, Source};
use crate::logic::{
    V0, V1, X, Z, held0, held1, known, matters, merge, monotone, not, sop, support,
};
use crate::values::{Trace, resolve};

pub const NONE: u32 = u32::MAX;
/// A node's key for a register's state inside its chip, not on a net.
pub const STATE: u32 = 1 << 31;
/// With STATE: a strobe's active function (STROBE | check), an output's
/// enable (ENABLE | output): each a path of its own.
pub const STROBE: u32 = 1 << 30;
pub const ENABLE: u32 = 1 << 29;

/// A point on a path: a time at a net (or a register's state), the node it
/// came from, the arc between, and the reference edge it goes back to.
#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub t: i64,
    pub parent: u32,
    pub key: u32,
    pub label: u32,
    pub event: i32,
}

#[derive(Clone, Copy, Debug)]
pub struct Tr {
    pub e: i64,
    pub l: i64,
    pub before: u8,
    pub after: u8,
    pub clean: bool,
    /// The nodes that set the earliest and the latest time.
    pub ce: u32,
    pub cl: u32,
    /// The times by the reference edge each part goes back to, where it
    /// goes back to more than one: an index into Waves::parts; else NONE.
    pub parts: u32,
}

/// What of a transition goes back to one reference edge.
#[derive(Clone, Copy, Debug)]
pub struct Part {
    pub event: i32,
    pub e: i64,
    pub l: i64,
    pub ce: u32,
    pub cl: u32,
}

/// A transition's parts: itself, or several by reference edge.
pub enum Parts<'a> {
    One([Part; 1]),
    Many(&'a [Part]),
}

impl std::ops::Deref for Parts<'_> {
    type Target = [Part];
    fn deref(&self) -> &[Part] {
        match self {
            Parts::One(p) => p,
            Parts::Many(s) => s,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Wave {
    pub init: u8,
    pub tr: Vec<Tr>,
    /// The asynchronous source it depends on, given the case's values, and
    /// when; None if none.
    pub asynch: Option<Taint>,
}

/// A wave's dependence on an asynchronous source: the source (an output's
/// index: an output on a clock of its chip's own, another oscillator, a
/// register on such a clock), and the stretch of time in which the wave
/// may follow it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Taint {
    pub src: u32,
    pub from: i64,
    pub to: i64,
}

/// All of time, for a source itself.
pub const ALWAYS: (i64, i64) = (i64::MIN / 4, i64::MAX / 4);

impl Taint {
    fn hull(a: Option<Taint>, b: Taint) -> Taint {
        match a {
            None => b,
            Some(a) => Taint {
                src: a.src,
                from: a.from.min(b.from),
                to: a.to.max(b.to),
            },
        }
    }

    /// Whether it may follow its source somewhere in [a, b].
    pub fn meets(&self, a: i64, b: i64) -> bool {
        self.from <= b && a <= self.to
    }
}

impl Wave {
    pub fn constant(v: u8) -> Wave {
        Wave {
            init: v,
            tr: Vec::new(),
            asynch: None,
        }
    }

    /// The value just before t: X inside a transition's window.
    pub fn at(&self, t: i64) -> u8 {
        let mut v = self.init;
        for tr in &self.tr {
            if tr.e >= t {
                break;
            }
            if tr.l >= t {
                return X;
            }
            v = tr.after;
        }
        v
    }

    fn same(&self, o: &Wave) -> bool {
        self.init == o.init
            && self.asynch == o.asynch
            && self.tr.len() == o.tr.len()
            && self.tr.iter().zip(&o.tr).all(|(a, b)| {
                a.e == b.e
                    && a.l == b.l
                    && a.before == b.before
                    && a.after == b.after
                    && a.clean == b.clean
            })
    }
}

/// A change's window at an output: its earliest and latest times, the
/// arcs that set them, and the input's times they come from.
#[derive(Clone, Copy, Debug)]
struct Win {
    e: i64,
    l: i64,
    le: u32,
    ll: u32,
    ie: i64,
    il: i64,
}

impl Win {
    fn widen(self, o: Win) -> Win {
        let (e, le, ie) = if o.e < self.e {
            (o.e, o.le, o.ie)
        } else {
            (self.e, self.le, self.ie)
        };
        let (l, ll, il) = if o.l > self.l {
            (o.l, o.ll, o.il)
        } else {
            (self.l, self.ll, self.il)
        };
        Win {
            e,
            l,
            le,
            ll,
            ie,
            il,
        }
    }
}

/// One input transition's effect at an output, through the arcs that
/// apply: a window per set of arcs (an enable's turn-on and turn-off).
#[derive(Clone, Debug)]
struct Effect {
    pin: usize,
    /// Which of the pin's transitions.
    k: usize,
    tr: Tr,
    event: i32,
    /// Its window at the output per set of arcs, and over them all, with
    /// the nodes it comes from.
    win: [Option<Win>; 2],
    union: Win,
    from: (u32, u32),
}

pub struct Waves<'a> {
    pub d: &'a Design,
    pub t: &'a Trace,
    pub fraction: f64,
    /// Options::monotone.
    pub monotone: bool,
    /// Options::cppr_across_edges.
    pub across: bool,
    pub net: Vec<Wave>,
    pub val: Vec<Wave>,
    pub en: Vec<Wave>,
    /// Registers' states as their chips' own functions see them.
    pub fb: Vec<Wave>,
    /// Registers' clears' and presets' waves, as their chips see them
    /// (true while they force the state).
    pub forces: Vec<Vec<Wave>>,
    pub nodes: Vec<Node>,
    pub parts: Vec<Vec<Part>>,
    pub notes: Vec<String>,
    /// The nets of loops whose waves didn't settle.
    pub unsettled: Vec<u32>,
    /// The cycle before's changes in flight at 0, by net: (earliest,
    /// latest).
    tails: Vec<Option<(i64, i64)>>,
    xw: Wave,
}

/// The path to a node from its reference edge, nodes first to last.
pub(crate) fn chain(nodes: &[Node], mut n: u32) -> Vec<u32> {
    let mut out = Vec::new();
    while n != NONE {
        out.push(n);
        n = nodes[n as usize].parent;
    }
    out.reverse();
    out
}

/// How far two paths share their nets from their reference edges: 0 if
/// they don't start at reference edges.
pub(crate) fn shared(nodes: &[Node], a: &[u32], b: &[u32]) -> usize {
    let (Some(&a0), Some(&b0)) = (a.first(), b.first()) else {
        return 0;
    };
    let (ra, rb) = (nodes[a0 as usize], nodes[b0 as usize]);
    if ra.parent != NONE || rb.parent != NONE || ra.event < 0 || rb.event < 0 {
        return 0;
    }
    let mut k = 0;
    while k < a.len() && k < b.len() && nodes[a[k] as usize].key == nodes[b[k] as usize].key {
        k += 1;
    }
    k
}

/// Common path pessimism's credit between a late time (at node `late`) and
/// an early one (`early`): where both paths go through the same nets from
/// their reference edges, the last shared net's spread; from different
/// edges only if `across`, each one's delay measured from its own edge.
/// Past the nets they share, a clock driver's skew (skew_credit).
pub(crate) fn credit(d: &Design, nodes: &[Node], late: u32, early: u32, across: bool) -> i64 {
    if late == NONE || early == NONE {
        return 0;
    }
    let (a, b) = (chain(nodes, late), chain(nodes, early));
    let k = shared(nodes, &a, &b);
    if k == 0 {
        return 0;
    }
    let (ra, rb) = (nodes[a[0] as usize], nodes[b[0] as usize]);
    let (x, y) = (nodes[a[k - 1] as usize], nodes[b[k - 1] as usize]);
    if ra.event == rb.event {
        // one edge: its own jitter is common too
        (x.t - y.t).max(0) + skew_credit(d, nodes, &a, &b, k)
    } else if across {
        ((x.t - ra.t) - (y.t - rb.t)).max(0)
    } else {
        0
    }
}

/// From where two paths from one edge part (at index k of both), stage
/// by stage while they go through the same kind of thing: through two
/// outputs of one clock driver, the spread its delay gives them less its
/// output skew; through two clock drivers of one part, less its part
/// skew; through a wire each, nothing, and on. A stage of any other kind
/// ends it (RFC 0048 9.1).
fn skew_credit(d: &Design, nodes: &[Node], a: &[u32], b: &[u32], k: usize) -> i64 {
    let driver = |n: &Node| -> Option<u32> {
        if n.key & STATE != 0 {
            return None;
        }
        match d.drivers.get(n.key as usize).map(|v| v.as_slice()) {
            Some([o]) => Some(d.outs[*o as usize].chip),
            _ => None,
        }
    };
    let mut total = 0;
    let mut i = k;
    while i < a.len() && i < b.len() {
        let (na, nb) = (nodes[a[i] as usize], nodes[b[i] as usize]);
        let (Some(ca), Some(cb)) = (driver(&na), driver(&nb)) else {
            break;
        };
        let (pa, pb) = (&d.chips[ca as usize], &d.chips[cb as usize]);
        if pa.model == "wire" && pb.model == "wire" {
            i += 1;
            continue;
        }
        let skew = match (pa.skew, pb.skew) {
            (Some(s), Some(_)) if ca == cb => s[0],
            (Some(s), Some(t)) if pa.part == pb.part => s[1].max(t[1]),
            _ => break,
        };
        // the spread the two stages' times have, at most the part's own
        // (a pin's load or extra delay isn't the part's to credit)
        let spread = |n: &Node| {
            d.label_delays
                .get(n.label as usize)
                .copied()
                .flatten()
                .and_then(|x| x.min.map(|m| x.max - m))
        };
        let (Some(sa), Some(sb)) = (spread(&na), spread(&nb)) else {
            break;
        };
        let (da, db) = (
            na.t - nodes[a[i - 1] as usize].t,
            nb.t - nodes[b[i - 1] as usize].t,
        );
        total += ((da - db).min(sa.min(sb)) - skew).max(0);
        i += 1;
    }
    total
}

pub fn event_time(e: u32, period: i64) -> i64 {
    (e / 2) as i64 * period + (e % 2) as i64 * (period / 2)
}

impl<'a> Waves<'a> {
    pub fn pin_wave(&self, chip: u32, p: u32) -> &Wave {
        match self.d.chips[chip as usize].source(p) {
            Source::Net(n) => &self.net[n as usize],
            Source::State(r) => &self.fb[r as usize],
            Source::Open => &self.xw,
        }
    }

    fn node(&mut self, t: i64, parent: u32, key: u32, label: u32) -> u32 {
        let event = if parent == NONE {
            -1
        } else {
            self.nodes[parent as usize].event
        };
        self.nodes.push(Node {
            t,
            parent,
            key,
            label,
            event,
        });
        (self.nodes.len() - 1) as u32
    }

    /// The wave of a function of a chip's pins through sets of arcs (one
    /// set for an output's value; turn-on and turn-off for an enable).
    pub(crate) fn eval(
        &mut self,
        chip: u32,
        func: Option<&crate::input::Sop>,
        inv: bool,
        sets: &[&[Arc]],
        key: u32,
    ) -> Wave {
        let (effects, mut cur, own, func, asynch, trs) = self.effects(chip, func, sets, key);
        let func = func.as_ref();
        let value = |f: Option<&crate::input::Sop>, vals: &[u8]| -> u8 {
            match f {
                Some(f) => sop(f, &|q| vals[q as usize]),
                None => X,
            }
        };
        let flip = |v: u8| if inv { not(v) } else { v };
        let init = flip(value(func, &cur));
        let mut out = Vec::new();
        let mut before = Vec::with_capacity(cur.len());
        let mut moving = vec![false; cur.len()];
        let mut distinct: Vec<(usize, usize)> = Vec::new();
        let mut moves: Vec<(u32, u8, u8)> = Vec::new();
        let mut by: Vec<(i32, Win, u32, u32)> = Vec::new();
        // the inputs' changes that reach the output somewhere; the others
        // still change the inputs' values, once they're over
        let mut timed: Vec<Vec<bool>> = trs.iter().map(|t| vec![false; t.len()]).collect();
        for x in &effects {
            timed[x.pin][x.k] = true;
        }
        let mut next = vec![0usize; trs.len()];
        let mut i = 0;
        while i < effects.len() {
            let mut j = i + 1;
            let mut end = effects[i].union.l;
            while j < effects.len() && effects[j].union.e <= end {
                end = end.max(effects[j].union.l);
                j += 1;
            }
            let cluster = &effects[i..j];
            i = j;
            let start = cluster.iter().map(|x| x.union.ie).min().unwrap_or(0);
            for (q, t) in trs.iter().enumerate() {
                while next[q] < t.len() && !timed[q][next[q]] && t[next[q]].0 < start {
                    if !own.get(q).copied().unwrap_or(false) {
                        cur[q] = t[next[q]].1;
                    }
                    next[q] += 1;
                }
            }
            before.clear();
            before.extend_from_slice(&cur);
            for x in cluster {
                cur[x.pin] = x.tr.after;
                next[x.pin] = next[x.pin].max(x.k + 1);
            }
            for _ in 0..3 {
                let v = flip(value(func, &cur));
                for (q, &o) in own.iter().enumerate() {
                    if o {
                        cur[q] = v;
                    }
                }
            }
            moving.fill(false);
            distinct.clear();
            for x in cluster {
                moving[x.pin] = true;
                if !distinct.contains(&(x.pin, x.k)) {
                    distinct.push((x.pin, x.k));
                }
            }
            let one = distinct.len() == 1;
            let all_clean = cluster.iter().all(|x| x.tr.clean);
            let (rb, ra) = (value(func, &before), value(func, &cur));
            let clean = match func {
                Some(fun) => {
                    let get = |q: u32| before[q as usize];
                    let mv = |q: u32| moving[q as usize];
                    if held1(fun, &get, &mv) || held0(fun, &get, &mv) {
                        continue;
                    }
                    if one && all_clean {
                        if known(rb) && known(ra) && rb != ra {
                            true
                        } else if rb == V0 && ra == V0 {
                            continue;
                        } else if rb == V1 && ra == V1 {
                            false
                        } else {
                            // a value not known: for every value of the
                            // inputs not known, as RFC 0048 4 has it
                            let p = cluster[0].pin;
                            match one_change(fun, inv, &before, &cur, &own, p) {
                                Some(OneChange::None) => continue,
                                Some(OneChange::Change) => true,
                                Some(OneChange::Glitch) => false,
                                None => rb == V0 || ra == V0,
                            }
                        }
                    } else if self.monotone
                        && all_clean
                        && distinct.len() == moves_of(cluster, &mut moves)
                    {
                        // several inputs, each changing once, all one way
                        // through the function: one change at most
                        if !monotone(fun, &moves) {
                            false
                        } else if known(rb) && rb == ra {
                            continue;
                        } else {
                            true
                        }
                    } else {
                        false
                    }
                }
                None => one && all_clean,
            };
            // an enable's turn-on or turn-off times, else either
            let set = if sets.len() == 2 && ra == V1 && rb != V1 {
                Some(0)
            } else if sets.len() == 2 && ra == V0 && rb != V0 {
                Some(1)
            } else {
                None
            };
            // by reference edge: each edge's earliest and latest, a part
            // for each stretch its effects cover (between two, nothing it
            // launched changes the output)
            by.clear();
            for x in cluster {
                let w = set.and_then(|s| x.win[s]).unwrap_or(x.union);
                by.push((x.event, w, x.from.0, x.from.1));
            }
            by.sort_by_key(|b| (b.0, b.1.e));
            let mut m = 0;
            for k in 1..by.len() {
                let (event, w, _, fl) = by[k];
                let b = &mut by[m];
                if event == b.0 && w.e <= b.1.l {
                    if w.l > b.1.l {
                        (b.1.l, b.1.ll, b.1.il, b.3) = (w.l, w.ll, w.il, fl);
                    }
                } else {
                    m += 1;
                    by[m] = by[k];
                }
            }
            by.truncate(m + 1);
            let mut parts = Vec::with_capacity(by.len());
            for &(event, w, fe, fl) in &by {
                // the input's times as far as they reach the output
                let fe = clip(&mut self.nodes, fe, w.ie);
                let fl = clip(&mut self.nodes, fl, w.il);
                let ce = self.node(w.e, fe, key, w.le);
                let cl = self.node(w.l, fl, key, w.ll);
                parts.push(Part {
                    event,
                    e: w.e,
                    l: w.l,
                    ce,
                    cl,
                });
            }
            let first = *parts.iter().min_by_key(|p| p.e).unwrap();
            let last = *parts.iter().max_by_key(|p| p.l).unwrap();
            let pi = if parts.len() > 1 {
                self.parts.push(parts);
                (self.parts.len() - 1) as u32
            } else {
                NONE
            };
            out.push(Tr {
                e: first.e,
                l: last.l,
                before: flip(rb),
                after: flip(ra),
                clean,
                ce: first.ce,
                cl: last.cl,
                parts: pi,
            });
        }
        Wave {
            init,
            tr: out,
            asynch,
        }
    }

    /// The effects at an output of its inputs' changes, in time order;
    /// the inputs' values before the window; which inputs are the output's
    /// own net; the function over the inputs' indices; the asynchronous
    /// source it depends on, if any; and each input's transitions, as
    /// (latest, value after).
    #[allow(clippy::type_complexity)] // eval's working set
    fn effects(
        &self,
        chip: u32,
        func: Option<&crate::input::Sop>,
        sets: &[&[Arc]],
        key: u32,
    ) -> (
        Vec<Effect>,
        Vec<u8>,
        Vec<bool>,
        Option<crate::input::Sop>,
        Option<Taint>,
        Vec<Vec<(i64, u8)>>,
    ) {
        debug_assert!(sets.len() <= 2);
        let mut pins: Vec<u32> = func.map(support).unwrap_or_default();
        for s in sets {
            for a in s.iter() {
                pins.extend(&a.from);
                if let Some(w) = &a.when {
                    pins.extend(support(w));
                }
            }
        }
        pins.sort_unstable();
        pins.dedup();
        let waves: Vec<&Wave> = pins.iter().map(|&p| self.pin_wave(chip, p)).collect();
        let idx = |p: u32| pins.binary_search(&p).ok();
        // the function over the pins' indices
        let lfunc: Option<crate::input::Sop> = func.map(|f| {
            f.iter()
                .map(|t| {
                    t.iter()
                        .map(|&(q, v)| (idx(q).unwrap_or(0) as u32, v))
                        .collect()
                })
                .collect()
        });
        let init: Vec<u8> = waves.iter().map(|w| w.init).collect();
        let trs: Vec<Vec<(i64, u8)>> = waves
            .iter()
            .map(|w| w.tr.iter().map(|t| (t.l, t.after)).collect())
            .collect();
        // inputs that don't change: no effects
        if waves.iter().all(|w| w.tr.is_empty()) {
            let asynch = taint_of(&waves, &pins, lfunc.as_ref(), sets, &[], &[], &[], &[]);
            return (Vec::new(), init, Vec::new(), lfunc, asynch, trs);
        }
        let f = self.fraction;
        let own_net = if key & STATE == 0 { Some(key) } else { None };
        let own: Vec<bool> = pins
            .iter()
            .map(|&p| {
                own_net.is_some_and(|n| self.d.chips[chip as usize].source(p) == Source::Net(n))
            })
            .collect();
        let func = lfunc.as_ref();
        // the stretches between the pins' transitions, and in each every
        // pin's value and whether it's changing
        let mut cuts: Vec<i64> = waves
            .iter()
            .flat_map(|w| w.tr.iter().flat_map(|t| [t.e, t.l + 1]))
            .collect();
        cuts.sort_unstable();
        cuts.dedup();
        let np = pins.len();
        let ns = cuts.len().saturating_sub(1);
        let mut sval = vec![X; ns * np];
        let mut sbusy = vec![false; ns * np];
        if func.is_some() {
            for (i, w) in waves.iter().enumerate() {
                let (mut k, mut v) = (0, w.init);
                for si in 0..ns {
                    let (a, b) = (cuts[si], cuts[si + 1]);
                    while k < w.tr.len() && w.tr[k].l < a {
                        v = w.tr[k].after;
                        k += 1;
                    }
                    let open = k < w.tr.len();
                    sbusy[si * np + i] = open && w.tr[k].e < b;
                    sval[si * np + i] = if open && w.tr[k].e < a { X } else { v };
                }
            }
        }
        let mut effects = Vec::with_capacity(cuts.len());
        let mut spans: Vec<(i64, i64)> = Vec::new();
        let closing = func.map_or(Vec::new(), |f| closing_inputs(f, &own));
        for (pi, &p) in pins.iter().enumerate() {
            // an output's own net, fed back (a latch's): its value counts,
            // its changes are the output's own
            if own[pi] {
                continue;
            }
            for (k, tr) in waves[pi].tr.iter().enumerate() {
                // a change that the closing of an input holding the output
                // (a latch's enable) makes, and that comes after it by the
                // hold: it finds that input closed
                let closed = closing
                    .iter()
                    .filter(|&&(q, _)| q != pi)
                    .find_map(|&(q, c)| {
                        self.after_closing(chip, &pins, &waves, q, c, pi, tr)
                            .map(|(e, l)| (q, c, e, l))
                    });
                // the stretches of a change in which the function can
                // answer it, with the other inputs as they are then: the
                // rest doesn't reach the output; between stretches the
                // input may or may not have changed yet
                spans.clear();
                if let Some(fun) = func {
                    let first = cuts.binary_search(&tr.e).unwrap_or(0);
                    for si in first..ns {
                        let (a, b) = (cuts[si], cuts[si + 1]);
                        if a > tr.l {
                            break;
                        }
                        let row = si * np;
                        let shut = |q: u32| {
                            closed.and_then(|(cq, c, e, l)| {
                                (q as usize == cq && a <= l && b > e).then_some(c)
                            })
                        };
                        let get = |q: u32| shut(q).unwrap_or(sval[row + q as usize]);
                        // (the output's own value changes with the output: a
                        // term that shares it with another still covers it,
                        // so it isn't moving here, only not known)
                        let mv = |q: u32| {
                            q as usize == pi
                                || shut(q).is_none() && !own[q as usize] && sbusy[row + q as usize]
                        };
                        if !held1(fun, &get, &mv) && matters(fun, pi as u32, &get, &mv) {
                            match spans.last_mut() {
                                Some(last) if last.1 + 1 == a => last.1 = b - 1,
                                _ => spans.push((a, b - 1)),
                            }
                        }
                    }
                } else {
                    spans.push((tr.e, tr.l));
                }
                let n_spans = spans.len();
                for (si, &(ne, nl)) in spans.iter().enumerate() {
                    let mut tr = *tr;
                    if si > 0 {
                        tr.before = X;
                    }
                    if si + 1 < n_spans {
                        tr.after = X;
                    }
                    // cut short by another input starting to change: that
                    // input's change sets when this one can first reach
                    // the output, so the earliest time goes back through it
                    let gate = (ne > tr.e)
                        .then(|| {
                            (0..pins.len())
                                .filter(|&q| q != pi && !own[q])
                                .flat_map(|q| waves[q].tr.iter())
                                .find(|t| t.e == ne)
                                .map(|t| {
                                    self.parts_of(t)
                                        .iter()
                                        .find(|x| x.e == ne)
                                        .map_or(t.ce, |x| x.ce)
                                })
                        })
                        .flatten();
                    for part in self.parts_of(&tr).iter() {
                        let (pe, pl) = (part.e.max(ne), part.l.min(nl));
                        if pe > pl {
                            continue;
                        }
                        let mut win = [None; 2];
                        let mut any: Option<Win> = None;
                        for (s, slot) in sets.iter().zip(win.iter_mut()) {
                            let mut w: Option<Win> = None;
                            for a in s.iter().filter(|a| a.from.contains(&p)) {
                                let (mut pe, mut pl) = (pe, pl);
                                if let Some(cond) = &a.when {
                                    match cond_hull(&waves, &pins, cond, pe, pl) {
                                        Some((e, l)) => {
                                            pe = e;
                                            pl = l;
                                        }
                                        None => continue,
                                    }
                                }
                                let x = Win {
                                    e: pe + a.d.lo(f),
                                    l: pl + a.d.hi(),
                                    le: a.label,
                                    ll: a.label,
                                    ie: pe,
                                    il: pl,
                                };
                                w = Some(w.map_or(x, |w| w.widen(x)));
                            }
                            if let Some(x) = w {
                                any = Some(any.map_or(x, |u| u.widen(x)));
                            }
                            *slot = w;
                        }
                        if let Some(union) = any {
                            effects.push(Effect {
                                pin: pi,
                                k,
                                tr,
                                event: part.event,
                                win,
                                union,
                                from: (
                                    match gate {
                                        Some(g) if pe > part.e => g,
                                        _ => part.ce,
                                    },
                                    part.cl,
                                ),
                            });
                        }
                    }
                }
            }
        }
        effects.sort_by_key(|x| (x.union.e, x.union.l));
        let asynch = taint_of(&waves, &pins, func, sets, &own, &cuts, &sval, &sbusy);
        (effects, init, own, lfunc, asynch, trs)
    }

    /// The net a pin's wire stages start from (the net itself without
    /// them).
    fn root_net(&self, mut n: u32) -> u32 {
        loop {
            let drv = &self.d.drivers[n as usize];
            if drv.len() != 1 {
                return n;
            }
            let c = &self.d.chips[self.d.outs[drv[0] as usize].chip as usize];
            match (c.model.as_str(), c.source(0)) {
                ("wire", Source::Net(m)) => n = m,
                _ => return n,
            }
        }
    }

    /// Whether an input's change comes after the closing of the input `q`
    /// (to `c`, which holds the output): every part of it goes back through
    /// that closing at q's net, and is no earlier than q's latest at the
    /// pin plus the hold the chip's check on that edge asks (with the
    /// paths' shared part credited). If so, the closing's window at the
    /// pin.
    #[allow(clippy::too_many_arguments)] // the input's and the closing's
    fn after_closing(
        &self,
        chip: u32,
        pins: &[u32],
        waves: &[&Wave],
        q: usize,
        c: u8,
        pi: usize,
        tr: &Tr,
    ) -> Option<(i64, i64)> {
        let d = self.d;
        let hold = d
            .checks
            .iter()
            .filter(|x| x.chip == chip)
            .find_map(|x| match &x.kind {
                crate::design::CheckKind::Setup {
                    pins: ps,
                    clock,
                    rise,
                    hold,
                    ..
                } if *clock == pins[q] && *rise == (c == V1) && ps.contains(&pins[pi]) => {
                    Some(*hold)
                }
                _ => None,
            })?;
        let Source::Net(n) = d.chips[chip as usize].source(pins[q]) else {
            return None;
        };
        let root = self.root_net(n);
        let mut window: Option<(i64, i64)> = None;
        for part in self.parts_of(tr).iter() {
            // the closing at q's net that this part goes back through
            let z = chain(&self.nodes, part.ce)
                .into_iter()
                .map(|i| self.nodes[i as usize])
                .find(|x| x.key == root)?;
            let rt = self.net[root as usize]
                .tr
                .iter()
                .find(|t| t.after == c && t.e <= z.t && z.t <= t.l)?;
            // and at the pin
            let et = waves[q]
                .tr
                .iter()
                .filter(|t| t.after == c && t.e >= rt.e)
                .min_by_key(|t| t.e)?;
            if part.e - (et.l + hold) + credit(self.d, &self.nodes, et.cl, part.ce, self.across) < 0
            {
                return None;
            }
            window = Some(window.map_or((et.e, et.l), |(e, l)| (e.min(et.e), l.max(et.l))));
        }
        window
    }

    /// A transition's parts by reference edge: one, unless it has several.
    pub fn parts_of(&self, tr: &Tr) -> Parts<'_> {
        if tr.parts != NONE {
            return Parts::Many(&self.parts[tr.parts as usize]);
        }
        let event = if tr.cl == NONE {
            -1
        } else {
            self.nodes[tr.cl as usize].event
        };
        Parts::One([Part {
            event,
            e: tr.e,
            l: tr.l,
            ce: tr.ce,
            cl: tr.cl,
        }])
    }

    /// A register's wave: its output's (fb false) or its state as its chip
    /// reads it back (fb true).
    fn reg(&mut self, oi: u32, fb: bool) -> Wave {
        let d = self.d;
        let o = &d.outs[oi as usize];
        let Kind::Reg {
            clock,
            rise,
            d: delay,
            label,
            clear,
            clear_value,
            preset,
            feedback,
            fb_label,
            ..
        } = &o.kind
        else {
            return Wave::constant(X);
        };
        let (dl, lab) = if fb {
            (feedback.unwrap_or(Delay::zero()), *fb_label)
        } else {
            (*delay, *label)
        };
        let key = if fb {
            STATE | oi
        } else {
            o.net.unwrap_or(STATE | oi)
        };
        let cw = self.pin_wave(o.chip, *clock).clone();
        let f = self.fraction;
        let mut out = Vec::new();
        for tr in &cw.tr {
            let (from, to) = if *rise { (V0, V1) } else { (V1, V0) };
            let possible = !tr.clean
                || (tr.before != tr.after || tr.before == X)
                    && (tr.before == from || tr.before == X)
                    && (tr.after == to || tr.after == X);
            if !possible {
                continue;
            }
            let ev = self.nodes[tr.cl as usize].event;
            if ev < 0 {
                continue;
            }
            let Some(&(_, old, new)) = self.t.loads[oi as usize].iter().find(|l| l.0 == ev as u32)
            else {
                if self.t.held[oi as usize].contains(&(ev as u32)) {
                    continue;
                }
                if tr.clean && tr.before == from && tr.after == to && !fb {
                    self.notes.push(format!(
                        "{}: an edge at event {ev} that phase A didn't load at",
                        d.out_name(oi)
                    ));
                }
                continue;
            };
            if old == new && known(new) {
                continue;
            }
            let ce = self.node(tr.e + dl.lo(f), tr.ce, key, lab);
            let cl = self.node(tr.l + dl.hi(), tr.cl, key, lab);
            out.push(Tr {
                e: tr.e + dl.lo(f),
                l: tr.l + dl.hi(),
                before: old,
                after: new,
                clean: tr.clean,
                ce,
                cl,
                parts: NONE,
            });
        }
        let forces: Vec<(crate::design::Force, u8)> =
            [(clear, *clear_value), (preset, 1 - *clear_value)]
                .into_iter()
                .filter_map(|(f, v)| f.clone().map(|f| (f, v)))
                .collect();
        let mut fw = Vec::new();
        for (force, value) in forces {
            let w = self.eval(o.chip, Some(&force.f), false, &[&force.arcs], key);
            for &tr in &w.tr {
                if tr.after == V0 && tr.before == V0 {
                    continue;
                }
                let after = if tr.after == V1 { value } else { X };
                out.push(Tr {
                    before: X,
                    after: merge(after, after),
                    clean: false,
                    ..tr
                });
            }
            fw.push(w);
        }
        if !fb {
            self.forces[oi as usize] = fw;
        }
        let init = self.t.init_state[oi as usize];
        Wave {
            init,
            tr: normalize(out),
            // a register on an asynchronous clock is in its domain
            asynch: cw.asynch.map(|t| Taint {
                to: t.to.saturating_add(dl.hi()),
                ..t
            }),
        }
    }

    fn output(&mut self, oi: u32) {
        let d = self.d;
        let o = &d.outs[oi as usize];
        let key = o.net.unwrap_or(STATE | oi);
        let mut val = match &o.kind {
            Kind::Comb { func, arcs } => self.eval(o.chip, func.as_ref(), o.inv, &[arcs], key),
            Kind::Reg { .. } => {
                self.fb[oi as usize] = self.reg(oi, true);
                self.reg(oi, false)
            }
            Kind::Osc { duty, jitter, .. } if o.net == Some(self.t.clock) => {
                // each edge within its jitter; a falling one where the
                // duty cycle's range puts it
                let (duty, jitter) = (*duty, *jitter);
                let p = self.t.period;
                let mut w = Wave::constant(V0);
                for e in 0..self.t.events {
                    let rise = e % 2 == 0;
                    let base = (e / 2) as i64 * p;
                    let (te, tl) = if rise {
                        (base - jitter, base + jitter)
                    } else {
                        (
                            base + p * duty.0 / 1000 - jitter,
                            base + p * duty.1 / 1000 + jitter,
                        )
                    };
                    let mut root = |t: i64| {
                        self.nodes.push(Node {
                            t,
                            parent: NONE,
                            key,
                            label: NONE,
                            event: e as i32,
                        });
                        (self.nodes.len() - 1) as u32
                    };
                    let ce = root(te);
                    let cl = if tl == te { ce } else { root(tl) };
                    w.tr.push(Tr {
                        e: te,
                        l: tl,
                        before: if rise { V0 } else { V1 },
                        after: if rise { V1 } else { V0 },
                        clean: true,
                        ce,
                        cl,
                        parts: NONE,
                    });
                }
                w
            }
            Kind::Osc { .. } | Kind::Async => Wave {
                asynch: Some(Taint {
                    src: oi,
                    from: ALWAYS.0,
                    to: ALWAYS.1,
                }),
                ..Wave::constant(X)
            },
        };
        let mut en = match &o.enable {
            Some(e) => self.eval(
                o.chip,
                Some(&e.f),
                false,
                &[&e.on, &e.off],
                STATE | ENABLE | oi,
            ),
            None => Wave::constant(V1),
        };
        if o.wire > 0 {
            for (w, key) in [(&mut val, key), (&mut en, STATE | ENABLE | oi)] {
                if let Some(t) = w.asynch.as_mut() {
                    t.to = t.to.saturating_add(o.wire);
                }
                for tr in w.tr.iter_mut() {
                    tr.e += o.wire;
                    tr.l += o.wire;
                    self.nodes.push(Node {
                        t: tr.e,
                        parent: tr.ce,
                        key,
                        label: 0,
                        event: self.nodes[tr.ce as usize].event,
                    });
                    tr.ce = (self.nodes.len() - 1) as u32;
                    self.nodes.push(Node {
                        t: tr.l,
                        parent: tr.cl,
                        key,
                        label: 0,
                        event: self.nodes[tr.cl as usize].event,
                    });
                    tr.cl = (self.nodes.len() - 1) as u32;
                }
            }
        }
        self.val[oi as usize] = val;
        self.en[oi as usize] = en;
    }

    fn net_wave(&mut self, n: u32) -> Wave {
        let d = self.d;
        let ni = n as usize;
        if let Some(r) = d.rail[ni].or(self.t.constant[ni]) {
            return Wave::constant(r);
        }
        let drv = &d.drivers[ni];
        let mut w = if drv.is_empty() {
            Wave::constant(if d.pulled[ni] { V1 } else { Z })
        } else if drv.len() == 1 && d.outs[drv[0] as usize].enable.is_none() {
            self.val[drv[0] as usize].clone()
        } else {
            self.bus(ni)
        };
        if let Some(p) = self.t.pinned[ni] {
            // a rise, fall or change happens once at most: pinned to the
            // same value before and after, it doesn't happen; a glitch may
            // still pulse
            let mut prev = w.init;
            w.tr.retain_mut(|tr| {
                tr.before = prev;
                tr.after = p;
                prev = p;
                !(tr.clean && tr.before == tr.after)
            });
        }
        // the cycle before's change still in flight: the net may change
        // until its latest, from wherever it was
        if let Some((e, l)) = self.tails[ni] {
            let mut root = |t: i64| {
                self.nodes.push(Node {
                    t,
                    parent: NONE,
                    key: n,
                    label: crate::design::TAIL,
                    event: -1,
                });
                (self.nodes.len() - 1) as u32
            };
            let (ce, cl) = (root(e), root(l));
            let init = w.init;
            w.tr.insert(
                0,
                Tr {
                    e,
                    l,
                    before: X,
                    after: init,
                    clean: false,
                    ce,
                    cl,
                    parts: NONE,
                },
            );
            w.init = X;
            w.tr = normalize(std::mem::take(&mut w.tr));
        }
        w
    }
}

impl Waves<'_> {
    /// A net with several drivers or a three-state one: a sweep through
    /// time. In each stretch between the drivers' transitions the net is
    /// changing if a driver that may be on is changing, or an enable is;
    /// else it has the value its drivers resolve to. A driver's change
    /// while it is surely off doesn't count.
    fn bus(&mut self, ni: usize) -> Wave {
        let d = self.d;
        let drv = &d.drivers[ni];
        let mut parts = std::mem::take(&mut self.parts);
        let nodes = &mut self.nodes;
        let vals: Vec<&Wave> = drv.iter().map(|&o| &self.val[o as usize]).collect();
        let ens: Vec<&Wave> = drv.iter().map(|&o| &self.en[o as usize]).collect();
        let mut bp: Vec<i64> = Vec::new();
        for w in vals.iter().chain(&ens) {
            for t in &w.tr {
                bp.push(t.e);
                bp.push(t.l + 1);
            }
        }
        bp.sort_unstable();
        bp.dedup();
        let res = |v: &[u8], e: &[u8]| {
            let (mut on, mut maybe) = (Vec::new(), Vec::new());
            for (v, e) in v.iter().zip(e) {
                match *e {
                    V1 => on.push(*v),
                    V0 => {}
                    _ => maybe.push(*v),
                }
            }
            resolve(&on, &maybe, d.pulled[ni])
        };
        let n = drv.len();
        let iv: Vec<u8> = vals.iter().map(|w| w.init).collect();
        let ie: Vec<u8> = ens.iter().map(|w| w.init).collect();
        let init = res(&iv, &ie);
        // per wave: the first transition not yet over
        let mut kv = vec![0usize; n];
        let mut ke = vec![0usize; n];
        let state = |w: &Wave, k: &mut usize, a: i64| -> (u8, Option<usize>) {
            while *k < w.tr.len() && w.tr[*k].l < a {
                *k += 1;
            }
            if *k < w.tr.len() && w.tr[*k].e <= a {
                (X, Some(*k))
            } else if *k == 0 {
                (w.init, None)
            } else {
                (w.tr[*k - 1].after, None)
            }
        };
        let mut out = Vec::new();
        let mut last = init;
        // the transition being built: its start, end, and contributors
        let mut seg: Option<(i64, i64, u8, Vec<Tr>)> = None;
        let mut cv = vec![X; n];
        let mut ce = vec![X; n];
        for (bi, &a) in bp.iter().enumerate() {
            let b = bp.get(bi + 1).copied().unwrap_or(a + 1);
            let mut contrib: Vec<Tr> = Vec::new();
            let mut offs: Vec<Tr> = Vec::new();
            let mut steady_on = 0;
            for i in 0..n {
                let (v, vc) = state(vals[i], &mut kv[i], a);
                let (e, ec) = state(ens[i], &mut ke[i], a);
                cv[i] = v;
                ce[i] = e;
                match ec {
                    // a driver letting go: the net keeps its value
                    Some(k) if ens[i].tr[k].after == V0 => offs.push(ens[i].tr[k]),
                    Some(k) => contrib.push(ens[i].tr[k]),
                    None if e == V1 => steady_on += 1,
                    None => {}
                }
                if let Some(k) = vc
                    && e != V0
                {
                    contrib.push(vals[i].tr[k]);
                }
            }
            // the net changes as one lets go only if another is surely on
            // all the while; else when the other turns on (one that may be
            // on and took over would overlap the one letting go: a
            // handover's to check)
            if steady_on > 0 {
                contrib.extend(offs);
            }
            if contrib.is_empty() {
                // a net no driver drives keeps the value it had (its own
                // capacitance, a 22V10's pin keeper): letting go of it
                // doesn't change it
                let now = match res(&cv, &ce) {
                    Z => last,
                    v => v,
                };
                if let Some((s0, s1, before, c)) = seg.take() {
                    let t = Self::joined(&mut parts, nodes, s0, s1, before, now, &c);
                    if !(t.before == t.after && known(t.before) && c.iter().all(|x| x.clean)) {
                        out.push(t);
                    }
                }
                last = now;
            } else {
                match &mut seg {
                    Some((_, s1, _, c)) => {
                        *s1 = b - 1;
                        for t in contrib {
                            if !c.iter().any(|x| x.ce == t.ce && x.cl == t.cl) {
                                c.push(t);
                            }
                        }
                    }
                    None => seg = Some((a, b - 1, last, contrib)),
                }
            }
        }
        if let Some((s0, s1, before, c)) = seg {
            out.push(Self::joined(&mut parts, nodes, s0, s1, before, X, &c));
        }
        self.parts = parts;
        // asynchronous while a driver that may be on is, or an enable is
        let mut asynch = None;
        for i in 0..n {
            if let Some(t) = ens[i].asynch {
                asynch = Some(Taint::hull(asynch, t));
            }
            let Some(t) = vals[i].asynch else {
                continue;
            };
            for (a, b) in maybe_on(ens[i]) {
                let (a, b) = (a.max(t.from), b.min(t.to));
                if a <= b {
                    asynch = Some(Taint::hull(
                        asynch,
                        Taint {
                            src: t.src,
                            from: a,
                            to: b,
                        },
                    ));
                }
            }
        }
        Wave {
            init,
            tr: out,
            asynch,
        }
    }

    /// One transition of a bus from the drivers' transitions in it, with
    /// their parts by reference edge, clipped to it.
    #[allow(clippy::too_many_arguments)] // the segment's fields
    fn joined(
        parts: &mut Vec<Vec<Part>>,
        nodes: &mut Vec<Node>,
        e: i64,
        l: i64,
        before: u8,
        after: u8,
        c: &[Tr],
    ) -> Tr {
        let clean = c.len() == 1 && c[0].clean;
        let mut by: Vec<Part> = Vec::new();
        for t in c {
            let ps = if t.parts != NONE {
                parts[t.parts as usize].clone()
            } else {
                let event = if t.cl == NONE {
                    -1
                } else {
                    nodes[t.cl as usize].event
                };
                vec![Part {
                    event,
                    e: t.e,
                    l: t.l,
                    ce: t.ce,
                    cl: t.cl,
                }]
            };
            for p in ps {
                let (pe, pl) = (p.e.max(e), p.l.min(l));
                if pe <= pl {
                    by.push(Part { e: pe, l: pl, ..p });
                }
            }
        }
        // a stretch between a driver's parts: the driver's change, as a whole
        if by.is_empty() {
            let t = c[0];
            let event = if t.cl == NONE {
                -1
            } else {
                nodes[t.cl as usize].event
            };
            by.push(Part {
                event,
                e,
                l,
                ce: t.ce,
                cl: t.cl,
            });
        }
        // by reference edge, a part per stretch
        by.sort_by_key(|b| (b.event, b.e));
        let mut m = 0;
        for k in 1..by.len() {
            let p = by[k];
            let b = &mut by[m];
            if p.event == b.event && p.e <= b.l {
                if p.l > b.l {
                    b.l = p.l;
                    b.cl = p.cl;
                }
            } else {
                m += 1;
                by[m] = p;
            }
        }
        by.truncate(m + 1);
        // the drivers' times as far as they reach the bus
        for b in by.iter_mut() {
            b.ce = clip(nodes, b.ce, b.e);
            b.cl = clip(nodes, b.cl, b.l);
        }
        let first = *by.iter().min_by_key(|p| p.e).unwrap();
        let last = *by.iter().max_by_key(|p| p.l).unwrap();
        let pi = if by.len() > 1 {
            parts.push(by);
            (parts.len() - 1) as u32
        } else {
            NONE
        };
        Tr {
            e,
            l,
            before,
            after,
            clean: clean && (before != after || !known(before)),
            ce: first.ce,
            cl: last.cl,
            parts: pi,
        }
    }
}

/// The stretches in which an enable's wave may be on: all but where it's
/// surely off.
fn maybe_on(w: &Wave) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let mut from = if w.init != V0 { Some(ALWAYS.0) } else { None };
    for t in &w.tr {
        if let Some(f) = from.take() {
            out.push((f, t.e - 1));
        }
        out.push((t.e, t.l));
        if t.after != V0 {
            from = Some(t.l + 1);
        }
    }
    if let Some(f) = from {
        out.push((f, ALWAYS.1));
    }
    out
}

/// When a function's output may follow an asynchronous input: the hull of
/// the stretches in which a tainted input can matter (before the inputs'
/// first changes, between them, after the last), within its own window,
/// later by its arcs' longest delay.
#[allow(clippy::too_many_arguments)] // effects' working set
fn taint_of(
    waves: &[&Wave],
    pins: &[u32],
    func: Option<&crate::input::Sop>,
    sets: &[&[Arc]],
    own: &[bool],
    cuts: &[i64],
    sval: &[u8],
    sbusy: &[bool],
) -> Option<Taint> {
    let np = pins.len();
    let ns = cuts.len().saturating_sub(1);
    let mut out: Option<Taint> = None;
    for (pi, w) in waves.iter().enumerate() {
        let Some(tw) = w.asynch else {
            continue;
        };
        if own.get(pi).copied().unwrap_or(false) {
            continue;
        }
        let dmax = sets
            .iter()
            .flat_map(|s| s.iter())
            .filter(|a| a.from.contains(&pins[pi]))
            .map(|a| a.d.hi())
            .max()
            .unwrap_or(0);
        let mut add = |a: i64, b: i64| {
            let (a, b) = (a.max(tw.from), b.min(tw.to));
            if a <= b {
                let t = Taint {
                    src: tw.src,
                    from: a,
                    to: b.saturating_add(dmax),
                };
                out = Some(Taint::hull(out, t));
            }
        };
        let Some(fun) = func else {
            add(tw.from, tw.to);
            continue;
        };
        let me = |q: u32| q as usize == pi;
        let first = cuts.first().copied().unwrap_or(ALWAYS.1);
        if matters(fun, pi as u32, &|q| waves[q as usize].init, &me) {
            add(ALWAYS.0, first - 1);
        }
        for si in 0..ns {
            let row = si * np;
            let get = |q: u32| sval[row + q as usize];
            if matters(fun, pi as u32, &get, &|q| me(q) || sbusy[row + q as usize]) {
                add(cuts[si], cuts[si + 1] - 1);
            }
        }
        if let Some(&last) = cuts.last() {
            let fin = |q: u32| {
                let w = waves[q as usize];
                w.tr.last().map_or(w.init, |t| t.after)
            };
            if matters(fun, pi as u32, &fin, &me) {
                add(last, ALWAYS.1);
            }
        }
    }
    out
}

/// The inputs a cluster of effects moves, one entry per pin: how many.
/// What one input's change does to a sum of products.
enum OneChange {
    None,
    Change,
    Glitch,
}

/// One input's (p's) change at a sum of products, exactly: for every value
/// of the inputs not known, its own fed-back value (at most one) whatever
/// the function leaves it at, whether the output may change, and whether
/// it may glitch (1 before and after with no term holding it). None where
/// that can't be told: the change's own values not known, more than ten
/// inputs not known, or the output not settling.
///
/// A change of p from or to a value not known (a clean one: once at most)
/// is each change it may be, from 0 or 1 to the other: where p keeps its
/// value nothing moves.
fn one_change(
    f: &crate::input::Sop,
    inv: bool,
    before: &[u8],
    after: &[u8],
    own: &[bool],
    p: usize,
) -> Option<OneChange> {
    if known(before[p]) && known(after[p]) {
        return one_change_known(f, inv, before, after, own, p);
    }
    let values = |v: u8| if known(v) { vec![v] } else { vec![V0, V1] };
    let mut out = OneChange::None;
    let (mut vb, mut va) = (before.to_vec(), after.to_vec());
    for b in values(before[p]) {
        for a in values(after[p]) {
            if a == b {
                continue;
            }
            vb[p] = b;
            va[p] = a;
            match one_change_known(f, inv, &vb, &va, own, p)? {
                OneChange::Glitch => return Some(OneChange::Glitch),
                OneChange::Change => out = OneChange::Change,
                OneChange::None => {}
            }
        }
    }
    Some(out)
}

/// one_change, for a change between values known.
fn one_change_known(
    f: &crate::input::Sop,
    inv: bool,
    before: &[u8],
    after: &[u8],
    own: &[bool],
    p: usize,
) -> Option<OneChange> {
    let mut owns = own.iter().enumerate().filter(|x| *x.1).map(|x| x.0);
    let (o, None) = (owns.next(), owns.next()) else {
        return None;
    };
    let unknown: Vec<usize> = (0..before.len())
        .filter(|&q| q != p && Some(q) != o && !known(before[q]))
        .collect();
    if unknown.len() > 10 {
        return None;
    }
    let flip = |v: u8| if inv { not(v) } else { v };
    let mut out = OneChange::None;
    let (mut vb, mut va) = (before.to_vec(), after.to_vec());
    for m in 0..1u32 << unknown.len() {
        for (i, &q) in unknown.iter().enumerate() {
            vb[q] = (m >> i & 1) as u8;
            va[q] = vb[q];
        }
        // the output's states before: its own value, where it has one, as
        // the function leaves it
        let states: Vec<Option<u8>> = match o {
            None => vec![None],
            Some(o) => [V0, V1]
                .into_iter()
                .filter(|&q| {
                    vb[o] = q;
                    flip(sop(f, &|i| vb[i as usize])) == q
                })
                .map(Some)
                .collect(),
        };
        if states.is_empty() {
            return None;
        }
        for st in states {
            if let (Some(o), Some(q)) = (o, st) {
                vb[o] = q;
                va[o] = q;
                // after: from its own value before, until it settles
                let mut settled = false;
                for _ in 0..4 {
                    let v = flip(sop(f, &|i| va[i as usize]));
                    if v == va[o] {
                        settled = true;
                        break;
                    }
                    va[o] = v;
                }
                if !settled {
                    return None;
                }
            }
            let (b, a) = (sop(f, &|i| vb[i as usize]), sop(f, &|i| va[i as usize]));
            if b != a {
                out = OneChange::Change;
            } else if b == V1 {
                // held only by a term without p, true before and after
                let holds = f.iter().any(|t| {
                    t.iter().all(|&(q, want)| {
                        q as usize != p && vb[q as usize] == want && va[q as usize] == want
                    })
                });
                if !holds {
                    return Some(OneChange::Glitch);
                }
            }
        }
    }
    Some(out)
}

/// The inputs that hold an output fed back from its own net, and the value
/// that does: with that input at it, the function is its own value for
/// every value of the others (a latch's enable, closed). Only for an
/// output with one own input and a dozen inputs at most.
fn closing_inputs(f: &crate::input::Sop, own: &[bool]) -> Vec<(usize, u8)> {
    let n = own.len();
    let mut ones = own.iter().enumerate().filter(|x| *x.1).map(|x| x.0);
    let (Some(o), None) = (ones.next(), ones.next()) else {
        return Vec::new();
    };
    if n > 12 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for q in (0..n).filter(|&q| q != o) {
        for c in [V0, V1] {
            let holds = (0..1u32 << n).all(|m| {
                let v = |i: u32| {
                    if i as usize == q {
                        c
                    } else {
                        (m >> i & 1) as u8
                    }
                };
                m >> q & 1 != 0 || sop(f, &v) == v(o as u32)
            });
            if holds {
                out.push((q, c));
            }
        }
    }
    out
}

fn moves_of(cluster: &[Effect], moves: &mut Vec<(u32, u8, u8)>) -> usize {
    moves.clear();
    for x in cluster {
        if !moves.iter().any(|m| m.0 == x.pin as u32) {
            moves.push((x.pin as u32, x.tr.before, x.tr.after));
        }
    }
    moves.len()
}

/// A node at time t, standing for n where a change's window is cut to the
/// part of it that reaches somewhere: n if that's its time.
fn clip(nodes: &mut Vec<Node>, n: u32, t: i64) -> u32 {
    if n == NONE || nodes[n as usize].t == t {
        return n;
    }
    let c = Node {
        t,
        ..nodes[n as usize]
    };
    nodes.push(c);
    (nodes.len() - 1) as u32
}

/// The earliest and latest times in [e, l] at which a condition over the
/// pins may be true (a pin changing then counted unknown), or None.
fn cond_hull(
    waves: &[&Wave],
    pins: &[u32],
    cond: &crate::input::Sop,
    e: i64,
    l: i64,
) -> Option<(i64, i64)> {
    let idx = |p: u32| pins.binary_search(&p).ok();
    let mut bp = vec![e, l + 1];
    for p in support(cond) {
        if let Some(i) = idx(p) {
            for t in &waves[i].tr {
                for x in [t.e, t.l + 1] {
                    if x > e && x <= l {
                        bp.push(x);
                    }
                }
            }
        }
    }
    bp.sort_unstable();
    bp.dedup();
    let mut hull: Option<(i64, i64)> = None;
    for w in bp.windows(2) {
        let (a, b) = (w[0], w[1]);
        let get = |q: u32| match idx(q) {
            Some(i) if waves[i].tr.iter().any(|t| t.e < b && t.l >= a) => X,
            Some(i) => waves[i].at(a),
            None => X,
        };
        if sop(cond, &get) != V0 {
            hull = Some(match hull {
                None => (a, b - 1),
                Some((s, _)) => (s, b - 1),
            });
        }
    }
    hull
}

/// Transitions in time order, those whose windows overlap made one that
/// may glitch.
fn normalize(mut tr: Vec<Tr>) -> Vec<Tr> {
    tr.sort_by_key(|t| (t.e, t.l));
    let mut out: Vec<Tr> = Vec::with_capacity(tr.len());
    for t in tr {
        if let Some(last) = out.last_mut()
            && t.e <= last.l
        {
            if t.l > last.l {
                last.l = t.l;
                last.cl = t.cl;
            }
            last.after = t.after;
            last.clean = false;
            continue;
        }
        out.push(t);
    }
    out
}

/// Phase B for one branch: every net's and output's wave.
pub fn run<'a>(d: &'a Design, t: &'a Trace, o: &crate::input::Options) -> Result<Waves<'a>, Error> {
    let no = d.outs.len();
    let mut w = Waves {
        d,
        t,
        fraction: o.fraction,
        monotone: o.monotone,
        across: o.cppr_across_edges,
        net: t.init.iter().map(|&v| Wave::constant(v)).collect(),
        val: vec![Wave::constant(X); no],
        en: vec![Wave::constant(V1); no],
        fb: (0..no).map(|o| Wave::constant(t.init_state[o])).collect(),
        forces: vec![Vec::new(); no],
        nodes: Vec::new(),
        parts: Vec::new(),
        notes: Vec::new(),
        unsettled: Vec::new(),
        tails: {
            let mut v = vec![None; d.nets.len()];
            for (n, e, l) in &o.tails {
                if let Some(&i) = d.net_index.get(n) {
                    v[i as usize] = Some((*e, *l));
                }
            }
            v
        },
        xw: Wave::constant(X),
    };
    for (gi, g) in d.order.iter().enumerate() {
        let nets: Vec<u32> = {
            let mut v: Vec<u32> = g.iter().filter_map(|&o| d.outs[o as usize].net).collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        for round in 0.. {
            for &o in g {
                w.output(o);
            }
            let mut changed = false;
            for &n in &nets {
                let nw = w.net_wave(n);
                if !nw.same(&w.net[n as usize]) {
                    changed = true;
                }
                w.net[n as usize] = nw;
            }
            if !d.looped[gi] || !changed {
                break;
            }
            if round > 64 {
                let names: Vec<&str> = nets.iter().map(|&n| d.nets[n as usize].as_str()).collect();
                w.notes.push(format!(
                    "a loop whose waves don't settle: {}",
                    names.join(", ")
                ));
                w.unsettled.extend(&nets);
                break;
            }
        }
    }
    Ok(w)
}
