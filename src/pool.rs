//! TigerStyle statically allocated archive pool, structured operators, and measurement-integrity ledger.
//!
//! All hot-path evolutionary operations (archive insertion, MAP-Elites & weighted parent selection,
//! complementary Pareto crossover pair selection, failure-guided repair lookup, simplification
//! targeting, island migration, and island resets) execute with **zero heap allocations**.

use crate::db::{Program, counts};

pub const MAX_ARCHIVE_PROGRAMS: usize = 4096;
pub const MAX_ISLANDS: usize = 32;
pub const MAX_SCENARIOS: usize = 16;
pub const MAX_MIGRANTS_PER_ISLAND: usize = 64;
pub const MAX_FAILED_RING: usize = 128;
pub const MAX_PARETO_FRONT: usize = 64;
pub const MAX_ISLAND_ELITES: usize = 128;

/// Four structured evolutionary mutation operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Operator {
    Mutate = 0,
    Crossover = 1,
    Repair = 2,
    Simplify = 3,
}

impl Operator {
    pub const ALL: [Operator; 4] = [Operator::Mutate, Operator::Crossover, Operator::Repair, Operator::Simplify];

    #[inline]
    pub const fn from_index(idx: usize) -> Self {
        match idx % 4 {
            0 => Operator::Mutate,
            1 => Operator::Crossover,
            2 => Operator::Repair,
            _ => Operator::Simplify,
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Operator::Mutate => "mutate",
            Operator::Crossover => "crossover",
            Operator::Repair => "repair",
            Operator::Simplify => "simplify",
        }
    }

    pub const fn prompt_guidance(self) -> &'static str {
        match self {
            Operator::Mutate => "Operator: Mutate. Make one focused algorithmic or implementation improvement over the parent while keeping all correctness gates green.",
            Operator::Crossover => "Operator: Crossover. Combine the complementary strengths of your parent and the Pareto partner below so the merged program dominates both across scenarios. Keep only merged ideas that pay on ./ne quick.",
            Operator::Repair => "Operator: Repair. Recent sibling attempts from this lineage failed (see failure diagnostics below). Diagnose the root cause of those failures and implement a clean, verified improvement that avoids those exact failure modes.",
            Operator::Simplify => "Operator: Simplify. Reduce code complexity, branching, allocations, and diff size relative to the parent while preserving or improving the score across every scenario.",
        }
    }
}

/// Exhaustive outcome classification for every attempted candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AttemptClass {
    Passed = 0,
    EvalFailed = 1,
    TimedOut = 2,
    AgentError = 3,
    Disqualified = 4,
    Noop = 5,
    SetupError = 6,
}

impl AttemptClass {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            AttemptClass::Passed => "passed",
            AttemptClass::EvalFailed => "eval_failed",
            AttemptClass::TimedOut => "timed_out",
            AttemptClass::AgentError => "agent_error",
            AttemptClass::Disqualified => "disqualified",
            AttemptClass::Noop => "noop",
            AttemptClass::SetupError => "setup_error",
        }
    }
}

/// Measurement-integrity ledger: EVERY attempted candidate remains in the denominator.
/// Strict invariant: `passed + failed_total() == attempted`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttemptStats {
    pub attempted: u64,
    pub passed: u64,
    pub eval_failed: u64,
    pub timed_out: u64,
    pub agent_error: u64,
    pub disqualified: u64,
    pub noop: u64,
    pub setup_error: u64,
}

impl AttemptStats {
    #[inline]
    pub const fn new() -> Self {
        Self {
            attempted: 0,
            passed: 0,
            eval_failed: 0,
            timed_out: 0,
            agent_error: 0,
            disqualified: 0,
            noop: 0,
            setup_error: 0,
        }
    }

    #[inline]
    pub const fn failed_total(&self) -> u64 {
        self.eval_failed + self.timed_out + self.agent_error + self.disqualified + self.noop + self.setup_error
    }

    #[inline]
    pub fn assert_invariants(&self) {
        assert_eq!(
            self.passed + self.failed_total(),
            self.attempted,
            "measurement-integrity violation: passed ({}) + failed ({}) != attempted ({})",
            self.passed,
            self.failed_total(),
            self.attempted
        );
    }

    #[inline]
    pub fn record(&mut self, class: AttemptClass) {
        self.attempted = self.attempted.checked_add(1).expect("attempted overflow");
        match class {
            AttemptClass::Passed => self.passed += 1,
            AttemptClass::EvalFailed => self.eval_failed += 1,
            AttemptClass::TimedOut => self.timed_out += 1,
            AttemptClass::AgentError => self.agent_error += 1,
            AttemptClass::Disqualified => self.disqualified += 1,
            AttemptClass::Noop => self.noop += 1,
            AttemptClass::SetupError => self.setup_error += 1,
        }
        self.assert_invariants();
    }

    #[inline]
    pub fn pass_rate(&self) -> f64 {
        if self.attempted == 0 {
            0.0
        } else {
            (self.passed as f64) / (self.attempted as f64)
        }
    }

    pub fn classify_program(p: &Program) -> AttemptClass {
        if counts(p) {
            AttemptClass::Passed
        } else if p.eval.stage == "noop" {
            AttemptClass::Noop
        } else if p.eval.stage == "setup" {
            AttemptClass::SetupError
        } else if p.eval.stage == "guard"
            || p.eval.stage == "integrity"
            || p.eval.stage == "audit"
            || (p.eval.ok && !counts(p))
        {
            AttemptClass::Disqualified
        } else if p.timed_out {
            AttemptClass::TimedOut
        } else if p.eval.stage == "agent" || p.idea.starts_with("(agent failed") {
            AttemptClass::AgentError
        } else {
            AttemptClass::EvalFailed
        }
    }

    pub fn from_programs(programs: &[Program]) -> Self {
        let mut stats = Self::new();
        for p in programs {
            if p.id == 0 && p.kind == "baseline" {
                continue;
            }
            stats.record(Self::classify_program(p));
        }
        stats.assert_invariants();
        stats
    }

    pub fn merge(&mut self, other: &AttemptStats) {
        self.attempted += other.attempted;
        self.passed += other.passed;
        self.eval_failed += other.eval_failed;
        self.timed_out += other.timed_out;
        self.agent_error += other.agent_error;
        self.disqualified += other.disqualified;
        self.noop += other.noop;
        self.setup_error += other.setup_error;
        self.assert_invariants();
    }
}

/// Fixed-size summary of a single program inside `ArchivePool`.
#[derive(Clone, Copy, Debug)]
pub struct ArchiveEntry {
    pub id: u32,
    pub parent_id: u32,
    pub island: u16,
    pub operator: Operator,
    pub active: bool,
    pub ok: bool,
    pub quarantined: bool,
    pub lines_changed: u32,
    pub children_count: u32,
    pub cell_hash: u64,
    pub score: f64,
    pub scenario_count: u8,
    pub scenarios: [f64; MAX_SCENARIOS],
}

impl ArchiveEntry {
    pub const EMPTY: Self = Self {
        id: 0,
        parent_id: 0,
        island: 0,
        operator: Operator::Mutate,
        active: false,
        ok: false,
        quarantined: false,
        lines_changed: 0,
        children_count: 0,
        cell_hash: 0,
        score: 0.0,
        scenario_count: 0,
        scenarios: [0.0; MAX_SCENARIOS],
    };

    #[inline]
    pub const fn is_eligible(&self) -> bool {
        self.active && self.ok && !self.quarantined
    }
}

/// Fixed-size record in the failure ring buffer (for failure-guided Repair operator).
#[derive(Clone, Copy, Debug)]
pub struct FailureRecord {
    pub program_id: u32,
    pub parent_id: u32,
    pub island: u16,
    pub class: AttemptClass,
    pub stage_hash: u64,
}

impl FailureRecord {
    pub const EMPTY: Self = Self {
        program_id: 0,
        parent_id: 0,
        island: 0,
        class: AttemptClass::EvalFailed,
        stage_hash: 0,
    };
}

/// Fixed-capacity ring buffer of recent failures (zero heap allocation).
#[derive(Clone, Copy, Debug)]
pub struct FailedRing {
    entries: [FailureRecord; MAX_FAILED_RING],
    head: usize,
    len: usize,
}

impl FailedRing {
    pub const fn new() -> Self {
        Self { entries: [FailureRecord::EMPTY; MAX_FAILED_RING], head: 0, len: 0 }
    }

    pub fn push(&mut self, rec: FailureRecord) {
        self.entries[self.head] = rec;
        self.head = (self.head + 1) % MAX_FAILED_RING;
        if self.len < MAX_FAILED_RING {
            self.len += 1;
        }
        assert!(self.len <= MAX_FAILED_RING);
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copies up to `out.len()` most recent failures matching `parent_id` (or any island failure if none match) into `out`.
    pub fn recent_for_parent(&self, parent_id: u32, island: u16, out: &mut [FailureRecord]) -> usize {
        let mut written = 0usize;
        if self.len == 0 || out.is_empty() {
            return 0;
        }
        for step in 0..self.len {
            if written >= out.len() {
                break;
            }
            let idx = (self.head + MAX_FAILED_RING - 1 - step) % MAX_FAILED_RING;
            let rec = self.entries[idx];
            if rec.parent_id == parent_id {
                out[written] = rec;
                written += 1;
            }
        }
        if written == 0 {
            for step in 0..self.len {
                if written >= out.len() {
                    break;
                }
                let idx = (self.head + MAX_FAILED_RING - 1 - step) % MAX_FAILED_RING;
                let rec = self.entries[idx];
                if rec.island == island {
                    out[written] = rec;
                    written += 1;
                }
            }
        }
        written
    }
}

impl Default for FailedRing {
    fn default() -> Self {
        Self::new()
    }
}

/// Fixed-capacity statically allocated archive pool for hot-path evolution decisions.
pub struct ArchivePool {
    entries: [ArchiveEntry; MAX_ARCHIVE_PROGRAMS],
    len: usize,
    island_count: usize,
    migrants: [[u32; MAX_MIGRANTS_PER_ISLAND]; MAX_ISLANDS],
    migrant_lens: [usize; MAX_ISLANDS],
    island_reset_floor: [u32; MAX_ISLANDS],
    failed_ring: FailedRing,
    total_inserted: u64,
    total_migrations: u64,
}

impl ArchivePool {
    pub fn new(island_count: usize) -> Self {
        assert!(island_count >= 1 && island_count <= MAX_ISLANDS, "island_count {island_count} out of 1..={MAX_ISLANDS}");
        Self {
            entries: [ArchiveEntry::EMPTY; MAX_ARCHIVE_PROGRAMS],
            len: 0,
            island_count,
            migrants: [[0; MAX_MIGRANTS_PER_ISLAND]; MAX_ISLANDS],
            migrant_lens: [0; MAX_ISLANDS],
            island_reset_floor: [0; MAX_ISLANDS],
            failed_ring: FailedRing::new(),
            total_inserted: 0,
            total_migrations: 0,
        }
    }

    pub fn new_boxed(island_count: usize) -> Box<Self> {
        Box::new(Self::new(island_count))
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn island_count(&self) -> usize {
        self.island_count
    }

    #[inline]
    pub fn total_migrations(&self) -> u64 {
        self.total_migrations
    }

    #[inline]
    pub fn failed_ring(&self) -> &FailedRing {
        &self.failed_ring
    }

    #[inline]
    pub fn entry_by_index(&self, idx: usize) -> &ArchiveEntry {
        assert!(idx < self.len);
        &self.entries[idx]
    }

    pub fn find_index(&self, id: u32) -> Option<usize> {
        for i in 0..self.len {
            if self.entries[i].active && self.entries[i].id == id {
                return Some(i);
            }
        }
        None
    }

    /// Inserts an entry with zero heap allocation. If full (`len == MAX_ARCHIVE_PROGRAMS`),
    /// evicts the lowest-scoring non-baseline slot (preferring ineligible slots first).
    pub fn insert(&mut self, mut entry: ArchiveEntry) -> usize {
        assert!(entry.score.is_finite(), "archive entry score must be finite");
        assert!((entry.island as usize) < self.island_count, "island {} >= {}", entry.island, self.island_count);
        assert!((entry.scenario_count as usize) <= MAX_SCENARIOS);
        entry.active = true;

        // Update parent's children count if present.
        if entry.id != 0
            && let Some(pidx) = self.find_index(entry.parent_id)
        {
            self.entries[pidx].children_count = self.entries[pidx].children_count.saturating_add(1);
        }

        let slot = if self.len < MAX_ARCHIVE_PROGRAMS {
            let s = self.len;
            self.len += 1;
            s
        } else {
            self.evict_victim()
        };

        self.entries[slot] = entry;
        self.total_inserted = self.total_inserted.checked_add(1).expect("insert overflow");
        self.assert_invariants();
        slot
    }

    fn evict_victim(&self) -> usize {
        assert_eq!(self.len, MAX_ARCHIVE_PROGRAMS);
        // Never evict baseline (id == 0) or global best.
        let best_idx = self.best_index();
        let mut victim: Option<usize> = None;
        // Pass 1: evict an ineligible (failed/quarantined) non-baseline slot first.
        for i in 0..self.len {
            if self.entries[i].id == 0 || Some(i) == best_idx {
                continue;
            }
            if !self.entries[i].is_eligible() {
                return i;
            }
            match victim {
                None => victim = Some(i),
                Some(v) if self.entries[i].score < self.entries[v].score => victim = Some(i),
                _ => {}
            }
        }
        victim.expect("archive of size MAX_ARCHIVE_PROGRAMS must have an evictable slot")
    }

    /// Marks an entry as disqualified/quarantined (e.g. after audit).
    pub fn disqualify(&mut self, id: u32) {
        if let Some(idx) = self.find_index(id) {
            self.entries[idx].ok = false;
            self.entries[idx].quarantined = true;
        }
    }

    pub fn record_failure(&mut self, rec: FailureRecord) {
        self.failed_ring.push(rec);
    }

    pub fn best_index(&self) -> Option<usize> {
        let mut best: Option<usize> = None;
        for i in 0..self.len {
            let e = &self.entries[i];
            if !e.is_eligible() {
                continue;
            }
            match best {
                None => best = Some(i),
                Some(b) if e.score > self.entries[b].score => best = Some(i),
                _ => {}
            }
        }
        best
    }

    pub fn best(&self) -> Option<&ArchiveEntry> {
        self.best_index().map(|i| &self.entries[i])
    }

    pub fn passed_count(&self) -> usize {
        let mut c = 0usize;
        for i in 0..self.len {
            if self.entries[i].is_eligible() {
                c += 1;
            }
        }
        c
    }

    /// Collects eligible indices belonging to `island` (including migrants) into `out` with zero allocation.
    fn collect_island_indices(&self, island: usize, out: &mut [usize]) -> usize {
        assert!(island < self.island_count);
        let floor = self.island_reset_floor[island];
        let mut n = 0usize;
        for i in 0..self.len {
            if n >= out.len() {
                break;
            }
            let e = &self.entries[i];
            if e.is_eligible() && e.id != 0 && (e.island as usize) == island && e.id > floor {
                out[n] = i;
                n += 1;
            }
        }
        let mlen = self.migrant_lens[island];
        for m in 0..mlen {
            if n >= out.len() {
                break;
            }
            let mid = self.migrants[island][m];
            if let Some(idx) = self.find_index(mid)
                && self.entries[idx].is_eligible()
            {
                let mut dup = false;
                for &existing in &out[..n] {
                    if existing == idx {
                        dup = true;
                        break;
                    }
                }
                if !dup {
                    out[n] = idx;
                    n += 1;
                }
            }
        }
        n
    }

    /// Zero-allocation MAP-Elites or weighted parent selection for `island`.
    pub fn select_parent(&self, island: usize, weighted: bool, lambda: f64, rand_u64: u64) -> Option<usize> {
        assert!(island < self.island_count);
        let best_idx = self.best_index()?;
        let mut pool = [0usize; MAX_ISLAND_ELITES];
        let pool_len = self.collect_island_indices(island, &mut pool);

        let unit = ((rand_u64 >> 11) as f64) / ((1u64 << 53) as f64);
        if pool_len == 0 {
            if unit < 0.5 {
                return Some(best_idx);
            }
            return self.find_index(0).filter(|&i| self.entries[i].is_eligible()).or(Some(best_idx));
        }

        if weighted {
            return Some(self.select_weighted(&pool[..pool_len], best_idx, lambda, unit));
        }

        // MAP-Elites: deduplicate by cell_hash keeping highest score per cell (stack-only).
        let mut elite_cells = [0u64; MAX_ISLAND_ELITES];
        let mut elite_idxs = [0usize; MAX_ISLAND_ELITES];
        let mut elite_len = 0usize;
        for &idx in &pool[..pool_len] {
            let e = &self.entries[idx];
            let mut found = None;
            for c in 0..elite_len {
                if elite_cells[c] == e.cell_hash {
                    found = Some(c);
                    break;
                }
            }
            match found {
                Some(c) => {
                    if e.score > self.entries[elite_idxs[c]].score {
                        elite_idxs[c] = idx;
                    }
                }
                None if elite_len < MAX_ISLAND_ELITES => {
                    elite_cells[elite_len] = e.cell_hash;
                    elite_idxs[elite_len] = idx;
                    elite_len += 1;
                }
                None => {}
            }
        }

        let pick = if unit < 0.2 || elite_len == 0 {
            best_idx
        } else if unit < 0.7 {
            elite_idxs[(rand_u64 as usize) % elite_len]
        } else {
            // Top-3 selection without heap sorting.
            let mut top = [usize::MAX; 3];
            let mut top_len = 0usize;
            for &idx in &pool[..pool_len] {
                let s = self.entries[idx].score;
                let mut pos = top_len;
                while pos > 0 && s > self.entries[top[pos - 1]].score {
                    if pos < 3 {
                        top[pos] = top[pos - 1];
                    }
                    pos -= 1;
                }
                if pos < 3 {
                    top[pos] = idx;
                    if top_len < 3 {
                        top_len += 1;
                    }
                }
            }
            top[(rand_u64 as usize) % top_len.max(1)]
        };
        assert!(self.entries[pick].is_eligible());
        Some(pick)
    }

    fn select_weighted(&self, pool: &[usize], best_idx: usize, lambda: f64, unit: f64) -> usize {
        let mut candidates = [0usize; MAX_ISLAND_ELITES + 1];
        let mut n = 0usize;
        let mut has_best = false;
        for &idx in pool {
            candidates[n] = idx;
            n += 1;
            if idx == best_idx {
                has_best = true;
            }
        }
        if !has_best {
            candidates[n] = best_idx;
            n += 1;
        }
        if n == 1 {
            return candidates[0];
        }
        let mut sum = 0.0f64;
        for &idx in &candidates[..n] {
            sum += self.entries[idx].score;
        }
        let mean = sum / (n as f64);
        let mut var = 0.0f64;
        for &idx in &candidates[..n] {
            let d = self.entries[idx].score - mean;
            var += d * d;
        }
        let sd = (var / (n as f64)).sqrt();
        let scale = if sd > 0.0 && sd.is_finite() { sd } else { 1.0 };

        let mut weights = [0.0f64; MAX_ISLAND_ELITES + 1];
        let mut total = 0.0f64;
        for i in 0..n {
            let e = &self.entries[candidates[i]];
            let z = (e.score - mean) / scale;
            let w = 1.0 / (1.0 + (-lambda * z).exp()) / (1.0 + e.children_count as f64).sqrt();
            weights[i] = w;
            total += w;
        }
        let mut pick = unit * total;
        for i in 0..n {
            if pick < weights[i] {
                return candidates[i];
            }
            pick -= weights[i];
        }
        candidates[n - 1]
    }

    /// Computes indices on the Pareto front over per-scenario scores into `out` with zero heap allocation.
    pub fn pareto_indices(&self, out: &mut [usize; MAX_PARETO_FRONT]) -> usize {
        let mut eligible = [0usize; MAX_PARETO_FRONT];
        let mut elen = 0usize;
        // Take top-scoring eligible programs (up to MAX_PARETO_FRONT) with scenarios.
        for i in 0..self.len {
            let e = &self.entries[i];
            if !e.is_eligible() || e.id == 0 {
                continue;
            }
            if elen < MAX_PARETO_FRONT {
                eligible[elen] = i;
                elen += 1;
            } else {
                // Replace the lowest-scoring member if this one scores higher.
                let mut min_pos = 0usize;
                for k in 1..elen {
                    if self.entries[eligible[k]].score < self.entries[eligible[min_pos]].score {
                        min_pos = k;
                    }
                }
                if e.score > self.entries[eligible[min_pos]].score {
                    eligible[min_pos] = i;
                }
            }
        }
        let mut front_len = 0usize;
        for a in 0..elen {
            let pa = &self.entries[eligible[a]];
            let mut dominated = false;
            for b in 0..elen {
                if a == b {
                    continue;
                }
                let pb = &self.entries[eligible[b]];
                let sc = (pa.scenario_count as usize).min(pb.scenario_count as usize);
                if sc == 0 {
                    continue;
                }
                let mut all_ge = true;
                let mut any_gt = false;
                for s in 0..sc {
                    if pb.scenarios[s] < pa.scenarios[s] {
                        all_ge = false;
                        break;
                    }
                    if pb.scenarios[s] > pa.scenarios[s] {
                        any_gt = true;
                    }
                }
                if all_ge && any_gt {
                    dominated = true;
                    break;
                }
            }
            if !dominated {
                out[front_len] = eligible[a];
                front_len += 1;
            }
        }
        front_len
    }

    /// Selects 2 complementary Pareto parents for the Crossover operator with zero heap allocation.
    /// Maximizes combined scenario upside `sum_s max(a[s], b[s]) - max(sum_a, sum_b)` so parents
    /// contribute genuinely distinct wins.
    pub fn select_crossover_pair(&self, rand_u64: u64) -> Option<(usize, usize)> {
        let mut front = [0usize; MAX_PARETO_FRONT];
        let flen = self.pareto_indices(&mut front);
        if flen < 2 {
            // Fall back to top 2 distinct eligible programs.
            let mut first: Option<usize> = None;
            let mut second: Option<usize> = None;
            for i in 0..self.len {
                let e = &self.entries[i];
                if !e.is_eligible() {
                    continue;
                }
                match first {
                    None => first = Some(i),
                    Some(f) if e.score > self.entries[f].score => {
                        second = first;
                        first = Some(i);
                    }
                    _ => match second {
                        None => second = Some(i),
                        Some(s) if e.score > self.entries[s].score => second = Some(i),
                        _ => {}
                    },
                }
            }
            return match (first, second) {
                (Some(a), Some(b)) => Some((a, b)),
                _ => None,
            };
        }

        let mut best_pair = (front[0], front[1]);
        let mut best_comp = f64::NEG_INFINITY;
        let offset = (rand_u64 as usize) % flen;
        for ai in 0..flen {
            let idx_a = front[(ai + offset) % flen];
            let pa = &self.entries[idx_a];
            for bi in (ai + 1)..flen {
                let idx_b = front[(bi + offset) % flen];
                let pb = &self.entries[idx_b];
                let sc = (pa.scenario_count as usize).min(pb.scenario_count as usize);
                let comp = if sc > 0 {
                    let mut env_sum = 0.0f64;
                    let mut sum_a = 0.0f64;
                    let mut sum_b = 0.0f64;
                    for s in 0..sc {
                        let va = pa.scenarios[s];
                        let vb = pb.scenarios[s];
                        sum_a += va;
                        sum_b += vb;
                        env_sum += if va > vb { va } else { vb };
                    }
                    // Complementary gain above the single stronger parent + average fitness tie-break.
                    (env_sum - sum_a.max(sum_b)) + 0.05 * (pa.score + pb.score)
                } else {
                    (pa.score + pb.score) + if pa.island != pb.island { 0.1 } else { 0.0 }
                };
                if comp > best_comp {
                    best_comp = comp;
                    best_pair = (idx_a, idx_b);
                }
            }
        }
        assert!(self.entries[best_pair.0].is_eligible() && self.entries[best_pair.1].is_eligible());
        assert_ne!(best_pair.0, best_pair.1);
        Some(best_pair)
    }

    /// Selects a high-scoring parent with elevated code complexity (`lines_changed`) for Simplify.
    pub fn select_simplify_parent(&self) -> Option<usize> {
        let best_idx = self.best_index()?;
        let best_score = self.entries[best_idx].score;
        let threshold = if best_score > 0.0 { best_score * 0.90 } else { best_score - 0.1 };
        let mut chosen = best_idx;
        let mut max_lines = self.entries[best_idx].lines_changed;
        for i in 0..self.len {
            let e = &self.entries[i];
            if e.is_eligible() && e.score >= threshold && e.lines_changed > max_lines {
                chosen = i;
                max_lines = e.lines_changed;
            }
        }
        Some(chosen)
    }

    /// Ring migration: copies each island's best program ID to the next island with zero heap allocation.
    pub fn migrate_ring(&mut self) -> usize {
        if self.island_count < 2 {
            return 0;
        }
        let mut island_best = [None::<u32>; MAX_ISLANDS];
        for (i, slot) in island_best.iter_mut().enumerate().take(self.island_count) {
            let mut pool = [0usize; MAX_ISLAND_ELITES];
            let plen = self.collect_island_indices(i, &mut pool);
            let mut best_id: Option<u32> = None;
            let mut best_score = f64::NEG_INFINITY;
            for &idx in &pool[..plen] {
                let e = &self.entries[idx];
                if e.score > best_score {
                    best_score = e.score;
                    best_id = Some(e.id);
                }
            }
            *slot = best_id;
        }
        let mut moved = 0usize;
        for (i, maybe_id) in island_best.iter().enumerate().take(self.island_count) {
            let Some(bid) = *maybe_id else { continue };
            let to = (i + 1) % self.island_count;
            let mlen = self.migrant_lens[to];
            let mut already = false;
            for m in 0..mlen {
                if self.migrants[to][m] == bid {
                    already = true;
                    break;
                }
            }
            if !already {
                if mlen < MAX_MIGRANTS_PER_ISLAND {
                    self.migrants[to][mlen] = bid;
                    self.migrant_lens[to] = mlen + 1;
                } else {
                    // Ring overwrite oldest migrant.
                    for m in 1..MAX_MIGRANTS_PER_ISLAND {
                        self.migrants[to][m - 1] = self.migrants[to][m];
                    }
                    self.migrants[to][MAX_MIGRANTS_PER_ISLAND - 1] = bid;
                }
                moved += 1;
                self.total_migrations += 1;
            }
        }
        self.assert_invariants();
        moved
    }

    /// FunSearch-style reset of the worse half of islands, zero heap allocation.
    pub fn reset_worse_half(&mut self, rand_u64: u64) -> usize {
        if self.island_count < 2 {
            return 0;
        }
        let mut scores = [(0usize, f64::NEG_INFINITY, None::<u32>); MAX_ISLANDS];
        let mut max_id = 0u32;
        for i in 0..self.len {
            if self.entries[i].active && self.entries[i].id > max_id {
                max_id = self.entries[i].id;
            }
        }
        for (i, item) in scores.iter_mut().enumerate().take(self.island_count) {
            let mut pool = [0usize; MAX_ISLAND_ELITES];
            let plen = self.collect_island_indices(i, &mut pool);
            let mut best_s = f64::NEG_INFINITY;
            let mut best_id = None;
            for &idx in &pool[..plen] {
                let e = &self.entries[idx];
                if e.score > best_s {
                    best_s = e.score;
                    best_id = Some(e.id);
                }
            }
            *item = (i, best_s, best_id);
        }
        // Insertion sort small fixed slice (<= 32 elements) ascending by best score.
        for i in 1..self.island_count {
            let key = scores[i];
            let mut j = i;
            while j > 0 && scores[j - 1].1 > key.1 {
                scores[j] = scores[j - 1];
                j -= 1;
            }
            scores[j] = key;
        }
        let half = self.island_count / 2;
        let better_count = self.island_count - half;
        let mut reset_count = 0usize;
        for w in 0..half {
            let worse_island = scores[w].0;
            let donor_pos = half + (((rand_u64.wrapping_add(w as u64)) as usize) % better_count);
            let Some(seed_id) = scores[donor_pos].2 else {
                continue;
            };
            self.island_reset_floor[worse_island] = max_id;
            self.migrants[worse_island][0] = seed_id;
            self.migrant_lens[worse_island] = 1;
            reset_count += 1;
        }
        self.assert_invariants();
        reset_count
    }

    pub fn assert_invariants(&self) {
        assert!(self.len <= MAX_ARCHIVE_PROGRAMS);
        assert!(self.island_count >= 1 && self.island_count <= MAX_ISLANDS);
        for i in 0..self.island_count {
            assert!(self.migrant_lens[i] <= MAX_MIGRANTS_PER_ISLAND);
        }
        assert!(self.failed_ring.len() <= MAX_FAILED_RING);
        if let Some(b) = self.best() {
            assert!(b.is_eligible(), "best entry must be eligible");
        }
    }
}

/// Computes a deterministic FNV-1a u64 hash of a program's MAP-Elites cell key.
pub fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn entry_from_program(p: &Program, island_count: usize) -> ArchiveEntry {
    let mut scenarios = [0.0f64; MAX_SCENARIOS];
    let mut sc = 0usize;
    let mut best_scen_hash = 0u64;
    let mut best_scen_val = f64::NEG_INFINITY;
    for (k, &v) in &p.eval.scenarios {
        if sc < MAX_SCENARIOS && v.is_finite() {
            scenarios[sc] = v;
            sc += 1;
        }
        if v.is_finite() && v > best_scen_val {
            best_scen_val = v;
            best_scen_hash = fnv1a_hash(k.as_bytes());
        }
    }
    let size_bin: u64 = match p.lines_changed {
        0..=40 => 0,
        41..=150 => 1,
        151..=500 => 2,
        _ => 3,
    };
    let cell_hash = best_scen_hash.wrapping_mul(0x100000001b3) ^ size_bin;
    let operator = match p.kind.as_str() {
        "crossover" => Operator::Crossover,
        "repair" => Operator::Repair,
        "simplify" => Operator::Simplify,
        _ => Operator::Mutate,
    };
    ArchiveEntry {
        id: p.id as u32,
        parent_id: p.parent.unwrap_or(0) as u32,
        island: (p.island % island_count.max(1)) as u16,
        operator,
        active: true,
        ok: p.eval.ok,
        quarantined: p.eval.ok && !counts(p),
        lines_changed: p.lines_changed as u32,
        children_count: 0,
        cell_hash,
        score: if p.eval.score.is_finite() { p.eval.score } else { 0.0 },
        scenario_count: sc as u8,
        scenarios,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempt_stats_strict_denominator_accounting() {
        let mut s = AttemptStats::new();
        s.record(AttemptClass::Passed);
        s.record(AttemptClass::EvalFailed);
        s.record(AttemptClass::TimedOut);
        s.record(AttemptClass::AgentError);
        s.record(AttemptClass::Disqualified);
        s.record(AttemptClass::Noop);
        s.record(AttemptClass::SetupError);
        assert_eq!(s.attempted, 7);
        assert_eq!(s.passed, 1);
        assert_eq!(s.failed_total(), 6);
        assert!((s.pass_rate() - (1.0 / 7.0)).abs() < 1e-12);
        s.assert_invariants();
    }

    #[test]
    fn crossover_picks_complementary_pareto_parents() {
        let mut pool = ArchivePool::new_boxed(2);
        let mut base = ArchiveEntry::EMPTY;
        base.id = 0;
        base.ok = true;
        base.score = 1.0;
        base.scenario_count = 2;
        base.scenarios[0] = 1.0;
        base.scenarios[1] = 1.0;
        pool.insert(base);

        let mut a = ArchiveEntry::EMPTY;
        a.id = 1;
        a.island = 0;
        a.ok = true;
        a.score = 5.0;
        a.scenario_count = 2;
        a.scenarios[0] = 9.0;
        a.scenarios[1] = 1.0;
        pool.insert(a);

        let mut b = ArchiveEntry::EMPTY;
        b.id = 2;
        b.island = 1;
        b.ok = true;
        b.score = 5.0;
        b.scenario_count = 2;
        b.scenarios[0] = 1.0;
        b.scenarios[1] = 9.0;
        pool.insert(b);

        let mut c = ArchiveEntry::EMPTY;
        c.id = 3;
        c.island = 0;
        c.ok = true;
        c.score = 4.0;
        c.scenario_count = 2;
        c.scenarios[0] = 4.0;
        c.scenarios[1] = 4.0;
        pool.insert(c);

        let (p1, p2) = pool.select_crossover_pair(7).unwrap();
        let id1 = pool.entry_by_index(p1).id;
        let id2 = pool.entry_by_index(p2).id;
        assert!((id1 == 1 && id2 == 2) || (id1 == 2 && id2 == 1), "expected complementary pair (1,2), got ({id1},{id2})");
    }
}
