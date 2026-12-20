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
    pub(crate) fn exceeds_budget(&self, c: &Config) -> bool {
        c.requests.is_some_and(|r| self.requests[1] > r)
            || c.dollars
                .is_some_and(|d| self.dollars.is_some_and(|v| v[1] > d))
    }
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
                if !matches!(b, "ollama" | "nemotron") {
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
        if self.exceeds_budget(c) {
            self.warnings.push("Estimated budget exceeded".into());
        }
        if self
            .table
            .iter()
            .any(|s| h.resolved.get(&s.model).is_some_and(|v| v.len() > 1))
        {
            self.warnings
                .push("Multiple provider versions observed for a selected model".into());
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
impl Evaluation<'_> {
    pub fn recommend(
        &self,
        fixed: Option<&Table>,
        reverse: Option<(&Proposal, String)>,
        cancel: impl Fn() -> bool,
    ) -> Result<Vec<Proposal>, String> {
        let Self { fit, draws, h, c } = self;
        c.check()?;
        if cancel() {
            return Err("Cancelled".into());
        }
        if let Some((p, _)) = &reverse {
            if !(5..=15).contains(&p.table.len())
                || p.table.iter().all(good)
                || p.table.iter().all(|s| !good(s))
                || p.table
                    .iter()
                    .any(|s| !c.models.contains(&s.model) && c.anchor.as_ref() != Some(&s.model))
            {
                return Err("Restore the previous matchup to reverse teams".into());
            }
        }
        if let Some(table) = fixed {
            if c.sizes.as_slice() != [table.len()] {
                return Err("Fixed table size mismatch".into());
            }
        }
        let required = if c.allow_subset { 0 } else { c.models.len() };
        if reverse.is_none() && c.sizes.iter().all(|&n| n < required) {
            return Err(format!(
                "{required} selected. Increase seats, remove models or allow a subset."
            ));
        }
        let k = c.models.len() + usize::from(c.anchor.is_some());
        let mut rng = ChaCha8Rng::seed_from_u64(c.seed);

        let mut seen = HashSet::new();
        let mut scores = Vec::new();
        let mut screen = |t: Table, scores: &mut Vec<(f64, Table)>| -> Result<(), String> {
            if cancel() {
                return Err("Cancelled".into());
            }
            if t.iter().all(|s| s.model == t[0].model)
                || c.models[..required]
                    .iter()
                    .any(|m| !t.iter().any(|s| &s.model == m))
                || !seen.insert(t.clone())
            {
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
                if n < required {
                    continue;
                }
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
                    if required == 0 {
                        for i in 0..k {
                            for j in 0..k {
                                if i != j {
                                    sets.push((vec![i; g], vec![j; n - g]));
                                }
                            }
                        }
                    }
                    for _ in 0..512 {
                        let mut seats: Vec<_> = (0..required)
                            .chain((required..n).map(|_| rng.gen_range(0..k)))
                            .collect();
                        seats.shuffle(&mut rng);
                        let evil = seats.split_off(g);
                        sets.push((seats, evil));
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
            let (bits, p) = draws.score(&fit.design(&t), DRAWS);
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
                exposure.push(format!("{ng} Good  {ne} Evil   {m}   ({count} games)"));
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
                why: exposure.join("\n"),
                bluffs,
                herring,
                reverse_of: reverse.as_ref().map(|x| x.1.clone()),
            };
            proposal.estimate(h, c);
            proposals.push(proposal);
        }
        proposals.sort_by(|a, b| b.bits.total_cmp(&a.bits));
        if proposals.is_empty() {
            return Err(if reverse.is_some() {
                "Reverse teams would omit a selection. Press R for a new lineup."
            } else {
                "No distinct matchup available"
            }
            .into());
        }
        let mut matchups = HashSet::new();
        let mut alternatives = Vec::new();
        let mut repeats = Vec::new();
        for proposal in proposals {
            let mut matchup = proposal
                .table
                .iter()
                .map(|s| (good(s), s.model.clone()))
                .collect::<Vec<_>>();
            matchup.sort();
            if matchups.insert(matchup) {
                alternatives.push(proposal)
            } else {
                repeats.push(proposal)
            }
        }
        alternatives.extend(repeats);
        alternatives.truncate(6);
        let mut proposals = alternatives;
        proposals.sort_by(|a, b| b.bits.total_cmp(&a.bits));
        Ok(proposals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_target_gets_a_seat_even_in_sampled_large_pools() {
        let h = History::default();
        let mut cfg = Config {
            models: (0..7).map(|i| format!("model-{i}")).collect(),
            sizes: vec![5, 7],
            ..Default::default()
        };
        let all = h
            .evaluate(&cfg)
            .unwrap()
            .recommend(None, None, || false)
            .unwrap();
        assert!(!all.is_empty());
        for p in all {
            assert_eq!(p.table.len(), 7);
            assert!(cfg
                .models
                .iter()
                .all(|m| p.table.iter().any(|s| s.model == *m)));
        }
        cfg.sizes = vec![5];
        assert!(h
            .evaluate(&cfg)
            .unwrap()
            .recommend(None, None, || false)
            .is_err());
        cfg.allow_subset = true;
        let subset = h
            .evaluate(&cfg)
            .unwrap()
            .recommend(None, None, || false)
            .unwrap();
        assert_eq!(subset[0].table.len(), 5);
    }

    #[test]
    fn rematch_preserves_markers_and_reverses_model_shares() {
        let h = History::default();
        let c = Config {
            models: vec!["a".into(), "b".into()],
            anchor: Some("reference".into()),
            ..Default::default()
        };
        let eval = h.evaluate(&c).unwrap();
        let report = eval.report();
        assert_eq!(report["pairs"].as_array().unwrap().len(), 1);
        assert_eq!(report["ratings"].as_array().unwrap().len(), 2);
        let mut p = eval.recommend(None, None, || false).unwrap().remove(0);
        for s in &mut p.table {
            s.model = if good(s) { "a" } else { "b" }.into();
        }
        let q = eval
            .recommend(None, Some((&p, "prior".into())), || false)
            .unwrap()
            .remove(0);
        assert_eq!(q.reverse_of.as_deref(), Some("prior"));
        assert_eq!(q.bluffs, p.bluffs);
        assert_eq!(q.herring, p.herring);
        for (a, b) in p.table.iter().zip(q.table) {
            assert_eq!((a.role, a.face), (b.role, b.face));
            assert_ne!(a.model, b.model)
        }
    }
    #[test]
    fn every_size_uses_legal_bags_and_budget_only_warns() {
        let mut rng = ChaCha8Rng::seed_from_u64(35);
        for n in 5..=15 {
            let table = bag(n, &mut rng, 0);
            crate::game::setup::validate_fixed_assignments(n, &assignments(&table)).unwrap();
        }
        let mut h = History::default();
        let mut c = Config {
            models: vec!["openrouter:a".into(), "openrouter:b".into()],
            ..Default::default()
        };
        for m in &c.models {
            h.prices.insert(m.clone(), [0., 0.01, 0.02]);
            for side in [true, false] {
                h.usage.insert(
                    buckets(m, "openrouter", 7, side)[0].clone(),
                    vec![[8., 10., 20.]; 6],
                );
            }
        }
        let t = bag(7, &mut rng, 0);
        let best = |c: &Config| {
            h.evaluate(c)
                .unwrap()
                .recommend(Some(&t), None, || false)
                .unwrap()
                .remove(0)
        };
        let a = best(&c);
        c.requests = Some(30);
        c.dollars = Some(1.);
        let b = best(&c);
        assert_eq!(a.table, b.table);
        assert_eq!(b.requests, [56; 2]);
        assert_eq!(b.dollars, Some([3.5; 2]));
        assert!(a.warnings.is_empty());
        assert!(b.warnings.iter().any(|s| s.contains("budget exceeded")));
    }
}
