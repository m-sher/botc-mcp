use super::*;
use rand::{seq::SliceRandom, Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Proposal {
    pub table: Table,
    pub bits: f64,
    pub good: f64,
    pub tried: usize,
    pub seed: u64,
    pub requests: [u64; 2],
    pub dollars: Option<[f64; 2]>,
    pub warnings: Vec<String>,
    pub why: String,
    pub bluffs: Vec<Character>,
    pub herring: Option<u8>,
    pub reverse_of: Option<String>,
}
fn good(s: &Seat) -> bool {
    s.role.team() == Team::Good
}
impl Proposal {
    pub fn reverse(&self) -> Table {
        let mut out = self.table.clone();
        for side in [true, false] {
            let opp: Vec<_> = self.table.iter().filter(|s| good(s) != side).collect();
            let n = self.table.len() - opp.len();
            let mut counts = BTreeMap::new();
            for s in &opp {
                *counts.entry(&s.model).or_insert(0usize) += 1;
            }
            let mut shares: Vec<_> = counts
                .into_iter()
                .map(|(m, k)| (k * n % opp.len(), k * n / opp.len(), m))
                .collect();
            shares.sort_by_key(|a| std::cmp::Reverse(a.0));
            let extra = n - shares.iter().map(|x| x.1).sum::<usize>();
            let mut names = shares
                .into_iter()
                .enumerate()
                .flat_map(|(i, (_, k, m))| std::iter::repeat_n(m, k + usize::from(i < extra)));
            for s in out.iter_mut().filter(|s| good(s) == side) {
                s.model = names.next().unwrap().clone();
            }
        }
        out
    }
    fn estimate(&mut self, h: &History, c: &Config) {
        let mut cost = Some([0.; 2]);
        let mut sparse = false;
        for s in &self.table {
            let b = s.model.split_once(':').map_or("grok", |x| x.0);
            if b != "openrouter" {
                if b != "ollama" {
                    cost = None;
                }
                continue;
            }
            let free = s.model.ends_with(":free");
            let data = buckets(&s.model, b, self.table.len(), good(s))
                .into_iter()
                .enumerate()
                .find_map(|(i, k)| h.usage.get(&k).map(|v| (i, v)));
            let Some((level, rows)) = data else {
                sparse = true;
                if !free {
                    cost = None
                };
                continue;
            };
            sparse |= level != 0 || rows.len() < 5;
            let mut requests: Vec<_> = rows.iter().map(|r| r[0] as u64).collect();
            requests.sort();
            for (i, k) in [rows.len() / 4, rows.len() * 3 / 4].into_iter().enumerate() {
                self.requests[i] += requests[k];
            }
            if !free {
                if let Some(price) = h.prices.get(&s.model) {
                    let mut costs: Vec<_> = rows
                        .iter()
                        .map(|r| r.iter().zip(price).map(|(a, b)| a * b).sum::<f64>())
                        .collect();
                    costs.sort_by(f64::total_cmp);
                    if let Some(v) = &mut cost {
                        v[0] += costs[rows.len() / 4];
                        v[1] += costs[rows.len() * 3 / 4];
                    }
                } else {
                    cost = None;
                }
            }
        }
        self.dollars = cost;
        if sparse {
            self.warnings
                .push("Limited usage data. OpenRouter counts may be incomplete.".into());
        }
        if cost.is_none() {
            self.warnings
                .push("Some costs unknown. CLI subscription usage is unpriced.".into());
        }
        if c.requests.is_some_and(|r| self.requests[1] > r)
            || c.dollars.is_some_and(|d| cost.is_some_and(|v| v[1] > d))
        {
            self.warnings.push("Estimated budget exceeded".into());
        }
        if self
            .table
            .iter()
            .any(|s| s.model.contains("latest") || s.model.contains("/auto"))
        {
            self.warnings
                .push("Mutable model alias. Version may change.".into());
        }
    }
}
fn bag(n: usize, rng: &mut ChaCha8Rng, index: usize) -> Table {
    use Character::*;
    if n == 7 && index == 0 {
        let mut t: Table = [
            Imp,
            Poisoner,
            Empath,
            Washerwoman,
            Monk,
            FortuneTeller,
            Undertaker,
        ]
        .map(|role| Seat {
            role,
            face: None,
            model: String::new(),
        })
        .into();
        t.shuffle(rng);
        return t;
    }
    crate::game::setup::build_bag(&crate::rng::SeededRng::from_seed(rng.gen()), n as u8)
        .unwrap()
        .assignments
        .into_iter()
        .map(|s| Seat {
            role: s.true_character,
            face: s.believed_character,
            model: String::new(),
        })
        .collect()
}
fn combinations(n: usize, k: usize) -> Vec<Vec<usize>> {
    fn go(v: &mut Vec<Vec<usize>>, p: &mut Vec<usize>, n: usize, k: usize) {
        if p.len() == n {
            v.push(p.clone());
            return;
        }
        for i in p.last().copied().unwrap_or(0)..k {
            if v.len() >= 4096 {
                return;
            }
            p.push(i);
            go(v, p, n, k);
            p.pop();
        }
    }
    let mut v = vec![];
    go(&mut v, &mut vec![], n, k);
    v
}
pub fn recommend(
    c: &Config,
    h: &History,
    fixed: Option<&Table>,
    reverse: Option<(&Proposal, String)>,
    cancel: impl Fn() -> bool,
) -> Result<Vec<Proposal>, String> {
    c.check()?;
    let fit = Fit::new(c, h)?;
    let k = c.models.len() + usize::from(c.anchor.is_some());
    let mut rng = ChaCha8Rng::seed_from_u64(c.seed);
    let draws = fit.draws(c.seed, 4096);
    let mut seen = HashSet::new();
    let mut scores = Vec::new();
    let mut screen = |t: Table, scores: &mut Vec<(f64, Table)>| -> Result<(), String> {
        if cancel() {
            return Err("Cancelled".into());
        }
        if t.iter().all(|s| s.model == t[0].model) || !seen.insert(t.clone()) {
            return Ok(());
        }
        let x = fit.design(&t);
        let (gain, _) = draws.score(&x, 128);
        scores.push((gain, t));
        Ok(())
    };
    if let Some((p, _)) = &reverse {
        screen(p.reverse(), &mut scores)?;
    } else {
        for &n in &c.sizes {
            let mut local = vec![];
            let first = fixed.cloned().unwrap_or_else(|| bag(n, &mut rng, 0));
            let g = first.iter().filter(|s| good(s)).count();
            let gs = combinations(g, k);
            let es = combinations(n - g, k);
            let mut sets = Vec::new();
            if gs.len() * es.len() <= 2048 {
                for a in &gs {
                    for b in &es {
                        sets.push((a.clone(), b.clone()));
                    }
                }
            } else {
                for i in 0..k {
                    for j in 0..k {
                        if i != j {
                            sets.push((vec![i; g], vec![j; n - g]));
                        }
                    }
                }
                for _ in 0..512 {
                    sets.push((
                        (0..g).map(|_| rng.gen_range(0..k)).collect(),
                        (g..n).map(|_| rng.gen_range(0..k)).collect(),
                    ));
                }
            }
            let bags = if fixed.is_some() {
                1
            } else {
                (1024 / sets.len()).clamp(1, 16)
            };
            for r in 0..bags {
                let t = if r == 0 {
                    first.clone()
                } else {
                    bag(n, &mut rng, r)
                };
                for (a, b) in &mut sets {
                    a.shuffle(&mut rng);
                    b.shuffle(&mut rng);
                    let mut left = a.iter();
                    let mut right = b.iter();
                    let mut table = t.clone();
                    for s in &mut table {
                        let i = if good(s) { left.next() } else { right.next() }.unwrap();
                        s.model = fit.models[*i].clone();
                    }
                    screen(table, &mut local)?;
                }
            }
            for _ in 0..2 {
                local.sort_by(|a, b| b.0.total_cmp(&a.0));
                for (_, t) in local.iter().take(6).cloned().collect::<Vec<_>>() {
                    for i in 0..n {
                        let mut changed = t.clone();
                        changed[i].model = fit.models[rng.gen_range(0..k)].clone();
                        screen(changed, &mut local)?;
                        let mut swapped = t.clone();
                        let j = rng.gen_range(0..n);
                        swapped[i].model = t[j].model.clone();
                        swapped[j].model = t[i].model.clone();
                        screen(swapped, &mut local)?;
                    }
                    if fixed.is_none() {
                        let mut new = bag(n, &mut rng, 1);
                        for side in [true, false] {
                            for (s, o) in new
                                .iter_mut()
                                .filter(|s| good(s) == side)
                                .zip(t.iter().filter(|s| good(s) == side))
                            {
                                s.model = o.model.clone();
                            }
                        }
                        screen(new, &mut local)?;
                    }
                }
            }
            local.sort_by(|a, b| b.0.total_cmp(&a.0));
            scores.extend(local.into_iter().take(32));
        }
    }
    let mut proposals = vec![];
    for (_, t) in scores {
        if cancel() {
            return Err("Cancelled".into());
        }
        let (bits, p) = draws.score(&fit.design(&t), 4096);
        let (herring, bluffs) = if let Some((old, _)) = &reverse {
            (old.herring, old.bluffs.clone())
        } else {
            let (rh, b) = crate::game::setup::setup_markers(
                &crate::rng::SeededRng::from_seed(rng.gen()),
                t.len() as u8,
                &assignments(&t),
                &t.iter().map(|s| s.role).collect::<Vec<_>>(),
            );
            (rh.map(|s| s.0), b)
        };
        let mut exposure = vec![];
        for m in t
            .iter()
            .map(|s| &s.model)
            .collect::<std::collections::BTreeSet<_>>()
        {
            let count = h
                .games
                .iter()
                .filter(|g| g.table.iter().any(|s| &s.model == m))
                .count();
            let ng = t.iter().filter(|s| good(s) && &s.model == m).count();
            let ne = t.iter().filter(|s| !good(s) && &s.model == m).count();
            exposure.push(format!("{m} {ng}G/{ne}E ({count} games)"));
        }
        let mut proposal = Proposal {
            table: t,
            bits,
            good: p,
            tried: seen.len(),
            seed: c.seed,
            requests: [0; 2],
            dollars: None,
            warnings: vec![],
            why: exposure.join(" · "),
            bluffs,
            herring,
            reverse_of: reverse.as_ref().map(|x| x.1.clone()),
        };
        proposal.estimate(h, c);
        proposals.push(proposal);
    }
    proposals.sort_by_key(|p| {
        (
            std::cmp::Reverse((p.bits * 1000.).round() as u64),
            p.requests[1],
            p.table.len(),
        )
    });
    proposals.truncate(6);
    Ok(proposals)
}
