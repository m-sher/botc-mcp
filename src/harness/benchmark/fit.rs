//! Penalized logistic regression in prior-standardized coordinates.
use super::*;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

const SCALE: f64 = 400.0 / std::f64::consts::LN_10;
const BASE: usize = 12;
const ROLES: usize = 22;
const STRIDE: usize = 2 + ROLES;
type Row = Vec<(usize, f64)>;

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
pub struct Priors {
    pub skill: f64,
    pub alignment: f64,
    pub side: f64,
    pub size: f64,
    pub role: f64,
    pub interaction: f64,
}
impl Default for Priors {
    fn default() -> Self {
        Self {
            skill: 350.,
            alignment: 175.,
            side: 150.,
            size: 100.,
            role: 100.,
            interaction: 75.,
        }
    }
}

pub struct Fit {
    pub models: Vec<String>,
    pub targets: usize,
    roles: Vec<Character>,
    prior: Priors,
    mean: Vec<f64>,
    chol: Vec<Vec<f64>>,
}
fn skill(i: usize) -> usize {
    BASE + ROLES + i * STRIDE
}
fn logistic(x: f64) -> f64 {
    1. / (1. + (-x).exp())
}
fn value(x: &Row, b: &[f64]) -> f64 {
    x.iter().map(|&(i, v)| v * b[i]).sum()
}
fn entropy(p: f64) -> f64 {
    if p <= 0. || p >= 1. {
        0.
    } else {
        -p * p.log2() - (1. - p) * (1. - p).log2()
    }
}
fn cholesky(mut a: Vec<Vec<f64>>) -> Result<Vec<Vec<f64>>, String> {
    for i in 0..a.len() {
        for j in 0..=i {
            let s = a[i][j] - (0..j).map(|k| a[i][k] * a[j][k]).sum::<f64>();
            if i == j && (!s.is_finite() || s <= 0.) {
                return Err("Invalid rating precision".into());
            }
            a[i][j] = if i == j { s.sqrt() } else { s / a[j][j] };
        }
    }
    Ok(a)
}
fn backward(l: &[Vec<f64>], x: &mut [f64]) {
    for i in (0..x.len()).rev() {
        x[i] = (x[i] - (i + 1..x.len()).map(|j| l[j][i] * x[j]).sum::<f64>()) / l[i][i];
    }
}
impl Fit {
    fn seat(&self, m: usize, c: Character) -> Row {
        let sign = if c.team() == Team::Good { 1. } else { -1. };
        let p = self.prior;
        let mut r = vec![(skill(m), p.skill), (skill(m) + 1, sign * p.side)];
        let count = self.roles.iter().filter(|a| a.team() == c.team()).count() as f64;
        for (k, &role) in self
            .roles
            .iter()
            .enumerate()
            .filter(|(_, a)| a.team() == c.team())
        {
            let d = f64::from(role == c) - 1. / count;
            r.push((BASE + k, d * p.role));
            r.push((skill(m) + 2 + k, d * p.interaction));
        }
        r
    }
    pub(super) fn design(&self, t: &Table) -> Row {
        let mut r = vec![0.; self.mean.len()];
        r[0] = self.prior.alignment;
        for i in 5..=15 {
            r[i - 4] = self.prior.size * (f64::from(i == t.len()) - 1. / 11.);
        }
        let g = t.iter().filter(|s| s.role.team() == Team::Good).count();
        for s in t {
            let m = self.models.iter().position(|x| x == &s.model).unwrap();
            let w = if s.role.team() == Team::Good {
                1. / g as f64
            } else {
                -1. / (t.len() - g) as f64
            };
            for (i, v) in self.seat(m, s.role) {
                r[i] += w * v;
            }
        }
        r.into_iter()
            .enumerate()
            .filter(|(_, v)| v.abs() > 1e-10)
            .map(|(i, v)| (i, v / SCALE))
            .collect()
    }
    pub fn new(cfg: &Config, h: &History) -> Result<Self, String> {
        let mut models = cfg.models.clone();
        for m in cfg.anchor.iter().chain(
            h.games
                .iter()
                .flat_map(|g| g.table.iter().map(|s| &s.model)),
        ) {
            if !models.contains(m) {
                models.push(m.clone());
            }
        }
        let n = skill(models.len());
        let mut fit = Self {
            models,
            targets: cfg.models.len(),
            roles: pool(),
            prior: cfg.priors,
            mean: vec![0.; n],
            chol: Vec::new(),
        };
        assert_eq!(fit.roles.len(), ROLES);
        let rows: Vec<_> = h
            .games
            .iter()
            .map(|g| (fit.design(&g.table), f64::from(g.good)))
            .collect();
        for _ in 0..80 {
            let mut a = vec![vec![0.; n]; n];
            for (i, row) in a.iter_mut().enumerate() {
                row[i] = 1.;
            }
            let mut d: Vec<_> = fit.mean.iter().map(|v| -v).collect();
            for (x, y) in &rows {
                let p = logistic(value(x, &fit.mean));
                for &(i, v) in x {
                    d[i] += (y - p) * v;
                    for &(j, w) in x {
                        a[i][j] += v * w * p * (1. - p);
                    }
                }
            }
            let l = cholesky(a)?;
            for i in 0..n {
                d[i] = (d[i] - (0..i).map(|j| l[i][j] * d[j]).sum::<f64>()) / l[i][i];
            }
            backward(&l, &mut d);
            let max = d.iter().map(|v| v.abs()).fold(0., f64::max);
            if max < 1e-8 {
                fit.chol = l;
                return Ok(fit);
            }
            for (v, x) in fit.mean.iter_mut().zip(d) {
                *v += x / max.max(1.);
            }
        }
        Err("Rating fit failed to converge".into())
    }
    pub fn draws(&self, seed: u64, n: usize) -> Draws {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let mut samples = Vec::new();
        for _ in 0..n / 2 {
            let mut z: Vec<_> = self
                .mean
                .iter()
                .map(|_| {
                    (-2. * (1. - rng.gen::<f64>()).ln()).sqrt()
                        * (std::f64::consts::TAU * rng.gen::<f64>()).cos()
                })
                .collect();
            backward(&self.chol, &mut z);
            for sign in [-1., 1.] {
                samples.push(
                    self.mean
                        .iter()
                        .zip(&z)
                        .map(|(m, v)| m + sign * v)
                        .collect::<Vec<f64>>(),
                );
            }
        }
        let mut pairs = Vec::new();
        for i in 0..self.targets {
            for j in 0..i {
                let above: Vec<_> = samples.iter().map(|s| s[skill(i)] > s[skill(j)]).collect();
                let p = above.iter().filter(|&&a| a).count() as f64 / n as f64;
                pairs.push((i, j, p, above));
            }
        }
        Draws { samples, pairs }
    }
    pub fn report(&self, h: &History, d: &Draws) -> Value {
        let n = d.samples.len() as f64;
        let mut ratings = Vec::new();
        for (i, m) in self.models.iter().take(self.targets).enumerate() {
            let stats = |r: Row| {
                let avg = value(&r, &self.mean);
                let sd = (d
                    .samples
                    .iter()
                    .map(|b| (value(&r, b) - avg).powi(2))
                    .sum::<f64>()
                    / n)
                    .sqrt();
                json!({"rating":1500.+avg,"interval":[1500.+avg-1.96*sd,1500.+avg+1.96*sd]})
            };
            let r = vec![(skill(i), self.prior.skill)];
            let side = |sign: f64| stats(vec![r[0], (skill(i) + 1, self.prior.side * sign)]);
            let ranks: Vec<_> = d
                .samples
                .iter()
                .map(|b| {
                    1 + (0..self.targets)
                        .filter(|&j| b[skill(j)] > b[skill(i)])
                        .count()
                })
                .collect();
            let games: Vec<_> = h
                .games
                .iter()
                .filter(|g| g.table.iter().any(|s| s.model == *m))
                .collect();
            let mut roles = serde_json::Map::new();
            for &c in &self.roles {
                let count = games
                    .iter()
                    .flat_map(|g| &g.table)
                    .filter(|s| s.role == c && s.model == *m)
                    .count();
                if count > 0 {
                    roles.insert(
                        c.display_name().into(),
                        json!({"seats":count,"estimate":stats(self.seat(i,c))}),
                    );
                }
            }
            ratings.push(json!({"model":m,"games":games.len(),"unrated":games.is_empty(),"overall":stats(r.clone()),"good":side(1.),"evil":side(-1.),"roles":roles,"expected_rank":ranks.iter().sum::<usize>() as f64/n,"first":ranks.iter().filter(|&&r|r==1).count() as f64/n,"resolved":h.resolved.get(m),"excluded":h.failures.get(m).copied().unwrap_or(0)}));
        }
        ratings.sort_by(|a, b| {
            a["expected_rank"]
                .as_f64()
                .unwrap()
                .total_cmp(&b["expected_rank"].as_f64().unwrap())
        });
        let pairs:Vec<_>=d.pairs.iter().map(|(i,j,p,_)|json!({"model":self.models[*i],"above":self.models[*j],"probability":p})).collect();
        json!({"version":VERSION,"games":h.games.len(),"ratings":ratings,"pairs":pairs,"entropy":d.entropy(),"excluded":h.excluded})
    }
}
pub struct Draws {
    samples: Vec<Vec<f64>>,
    pairs: Vec<(usize, usize, f64, Vec<bool>)>,
}
impl Draws {
    fn entropy(&self) -> f64 {
        self.pairs.iter().map(|x| entropy(x.2)).sum::<f64>() / self.pairs.len().max(1) as f64
    }
    // Conditioning on a win weights each posterior draw by its predicted win probability.
    pub(super) fn score(&self, x: &Row, limit: usize) -> (f64, f64) {
        let ps: Vec<_> = self
            .samples
            .iter()
            .take(limit)
            .map(|b| logistic(value(x, b)))
            .collect();
        let n = ps.len() as f64;
        let p = ps.iter().sum::<f64>() / n;
        let mut gain = 0.;
        for (_, _, _, above) in &self.pairs {
            let (mut all, mut yes) = (0., 0.);
            for (&w, &a) in ps.iter().zip(above) {
                if a {
                    all += 1.;
                    yes += w;
                }
            }
            if p > 0. && p < 1. {
                gain += entropy(all / n)
                    - p * entropy(yes / (n * p))
                    - (1. - p) * entropy((all - yes) / (n * (1. - p)));
            }
        }
        ((gain / self.pairs.len().max(1) as f64).max(0.), p)
    }
}
