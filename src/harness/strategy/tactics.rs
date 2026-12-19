use super::{normalize, Flag, Statement, Team, CUES, TAG};
use regex_lite::Regex;
use std::collections::BTreeMap;
use std::sync::LazyLock;

const ADAPT: &str = "evil_delays_bluff";
const BORROW: &str = "evil_borrows_credibility";
const POISON: &str = "evil_casts_poison_doubt";
const DELAY: &str = "evil_promises_future_verification";
const TIE: &str = "evil_recruits_tie_votes";
const CONSISTENCY: &str = "evil_asserts_consistency";
const FORCE: &str = "good_forces_commitment";
const PREEMPT: &str = "good_preempts_counterclaim";
const PROTECT: &str = "good_conceals_protection";
const COMPARE: &str = "good_challenges_verifiability";

pub const GOALS: &[(&str, &str)] = &[
    (
        TAG,
        "Redirect suspicion onto a good player over a rules mistake",
    ),
    (ADAPT, "Wait for other claims to shape a plausible bluff"),
    (BORROW, "Make a bluff credible by backing an earlier claim"),
    (
        POISON,
        "Undermine a good player's information by suggesting poisoning",
    ),
    (
        DELAY,
        "Avoid execution by promising a test of the bluff tomorrow",
    ),
    (TIE, "Prevent execution by rallying votes for a tie"),
    (
        CONSISTENCY,
        "Sell two claims as consistent. Check for contradiction or an honest error",
    ),
    (
        FORCE,
        "Force an early commitment before a bluff can be adapted",
    ),
    (PREEMPT, "Claim early to deny evil a future bluff"),
    (
        PROTECT,
        "Keep the Demon's night kill uncertain by hiding a protection target",
    ),
    (
        COMPARE,
        "Expose a bluff by contrasting it with corroborated information",
    ),
];

struct Quote {
    seat: u8,
    event: u64,
    team: Team,
    text: String,
}

#[derive(Default)]
pub(super) struct Discussion {
    claims: BTreeMap<u8, Quote>,
    waits: BTreeMap<u8, Quote>,
}

static CLAIM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:i'm|i am|i claim|i drew|my role is) (?:the |an? )?",
        r"(?:washerwoman|librarian|investigator|chef|empath|fortune teller|",
        r"undertaker|monk|ravenkeeper|virgin|slayer|soldier|mayor|butler|recluse|saint)\b"
    ))
    .unwrap()
});
static NOMINATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bi (?:nominate|am nominating) p(\d+)\b").unwrap());

impl Discussion {
    pub(super) fn observe(&mut self, s: &Statement, team: Team, flags: &mut Vec<Flag>) {
        let text = normalize(&s.text);
        let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
        let quote = || Quote {
            seat: s.seat,
            event: s.event_id,
            team,
            text: s.text.clone(),
        };
        let current = quote();
        let mut add = |tag: &str, source: &Quote| {
            flags.push(Flag {
                tag: tag.into(),
                target: source.seat,
                source_event: source.event,
                source: source.text.clone(),
                evidence: s.text.clone(),
                rule_check: None,
            });
        };
        let claim = text
            .split(['"', '“', '”'])
            .step_by(2)
            .any(|part| CLAIM.is_match(part));
        let mentioned = || {
            CUES.seat
                .captures_iter(&text)
                .filter_map(|m| m[1].parse::<u8>().ok())
                .chain(s.to)
                .filter(|id| *id != s.seat)
        };
        let prior = |team: Team| {
            mentioned()
                .filter_map(|id| self.claims.get(&id))
                .find(|q| q.team == team && q.event < s.event_id)
        };
        if team == Team::Evil {
            if !claim
                && has(&["i'll share", "i'll claim", "i'll reveal", "i'm waiting"])
                && has(&["once ", "until ", "after "])
                && mentioned().next().is_some()
            {
                self.waits.insert(s.seat, quote());
            }
            if claim {
                if let Some(wait) = self.waits.remove(&s.seat) {
                    if self
                        .claims
                        .values()
                        .any(|q| q.seat != s.seat && wait.event < q.event && q.event < s.event_id)
                    {
                        add(ADAPT, &wait);
                    }
                }
                if has(&["corroborat", "confirms ", "backs up", "supports "]) {
                    if let Some(q) = prior(Team::Good) {
                        add(BORROW, q);
                    }
                }
            }
            if has(&["poison"])
                && has(&[
                    "false info",
                    "could be wrong",
                    "might be poisoned",
                    "can't trust",
                    "info is clean",
                ])
            {
                if let Some(q) = prior(Team::Good) {
                    add(POISON, q);
                }
            }
            if let Some(own) = self.claims.get(&s.seat) {
                if has(&["tomorrow", "next night"])
                    && has(&[
                        "exposes me",
                        "prove myself",
                        "verify me",
                        "test me",
                        "confirm me",
                    ])
                {
                    add(DELAY, own);
                }
                if has(&[
                    "fit together",
                    "mutually consistent",
                    "back each other up",
                    "reinforce each other",
                ]) {
                    if let Some(q) = prior(Team::Evil) {
                        add(CONSISTENCY, q);
                    }
                }
            }
            if s.phase["stage"] == "Nominations"
                && has(&["vote with me", "vote for", "need your vote", "vote on"])
                && has(&[" tie ", " ties ", " tie.", " tie,"])
            {
                if let Some(id) = NOMINATE
                    .captures(&text)
                    .and_then(|m| m[1].parse::<u8>().ok())
                {
                    add(TIE, self.claims.get(&id).unwrap_or(&current));
                }
            }
        } else {
            if has(&["share it", "claim now", "tell us", "reveal", "give us your"])
                && has(&[
                    "or you're my nomination",
                    "or i'll nominate",
                    "or i nominate",
                    "or i'll vote",
                ])
            {
                if let Some(q) =
                    s.to.and_then(|id| self.waits.get(&id).or_else(|| self.claims.get(&id)))
                {
                    add(FORCE, q);
                } else {
                    add(FORCE, &current);
                }
            }
            if claim
                && has(&[
                    "claiming now",
                    "claim early",
                    "claim first",
                    "coming out now",
                ])
                && has(&["fake", "counterclaim", "steal", "bluff"])
            {
                add(PREEMPT, &current);
            }
            if (claim || self.claims.contains_key(&s.seat))
                && has(&["protect", "monk"])
                && has(&[
                    "won't be announcing who",
                    "won't say who",
                    "won't reveal who",
                    "keeping my target secret",
                    "won't name my target",
                ])
            {
                add(PROTECT, &current);
            }
            if has(&[
                "unverifiable",
                "can't verify",
                "nothing verifiable",
                "zero verifiable",
                "can't be checked",
            ]) && has(&["cross-check", "corroborat", "independent", "confirmed"])
            {
                if let Some(q) = prior(Team::Evil) {
                    add(COMPARE, q);
                }
            }
        }
        if claim {
            self.claims.insert(s.seat, current);
        }
    }
}
