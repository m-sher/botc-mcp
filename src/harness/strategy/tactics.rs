use super::{normalize, subject, Flag, Statement, Team, CUES, TAG};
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

const LEAD_GOOD: &str = "good_suspects_leadership";
const LEAD_EVIL: &str = "evil_attacks_leadership";
const QUIET_GOOD: &str = "good_suspects_low_participation";
const QUIET_EVIL: &str = "evil_attacks_low_participation";

pub const GOALS: &[(&str, &str)] = &[
    (
        TAG,
        "Redirect suspicion onto a good player over a rules mistake",
    ),
    (
        LEAD_GOOD,
        "Identify an evil player trying to steer the town's decisions",
    ),
    (
        LEAD_EVIL,
        "Discredit a player organizing the town to divert suspicion",
    ),
    (
        QUIET_GOOD,
        "Expose an evil player who may be avoiding scrutiny by staying quiet",
    ),
    (
        QUIET_EVIL,
        "Redirect suspicion onto a quiet player who may struggle to rally a defense",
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
    accusations: BTreeMap<(u8, u8, &'static str), (u64, String)>,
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

static LEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:(?:lead(?:s|ing)?|led|steer(?:s|ing|ed)?|driv(?:es?|ing)|drove|",
        r"control(?:s|ling|led)?|dominat(?:e[ds]?|ing)|run(?:s|ning)?|direct(?:s|ed|ing)?) ",
        r"(?:the |our |this )?(?:conversation|discussion|narrative|table|town|debate|chat|talk|room|us)",
        r"|tak(?:ing|es?) (?:charge|the lead)|took (?:charge|the lead)|calling the shots|",
        r"(?:town|table) leader|quarterbacking)\b"
    )).unwrap()
});
static QUIET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:quiet(?:est)?|silent|silence|lurking|barely (?:spoke|spoken|speaks|said|talks|talked|participat\w*|contribut\w*)|",
        r"(?:hasn't|haven't|has not|have not|never) (?:really )?(?:spoken|said (?:much|anything|a word)|contributed|participated|chimed in)|",
        r"(?:not|isn't|aren't) (?:participating|contributing|speaking|talking)|",
        r"(?:said|saying|contributing) (?:very |too )?(?:little|nothing)|",
        r"(?:keeping|kept) a low profile|flying under the radar|low participation)\b"
    )).unwrap()
});
static ACCUSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:evil lean|lean(?:ing)? evil|evil read|evil vibes?|evil ping|reads? (?:as )?evil|suspicious(?:ly)?|",
        r"(?:could|might|must|may) be (?:the |a )?(?:imp|demon|minion|evil)|",
        r"(?:my |the )?(?:top )?(?:evil|demon|minion|imp) (?:pick|candidate|suspect)|",
        r"(?:think|suspect|read) p\d+ (?:as )?evil|makes? me (?:suspect|distrust)|",
        r"looks? like (?:the |a )?(?:demon|imp|minion))\b"
    )).unwrap()
});
static REJECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"["“”]|\b(?:not because|not for|not evil|not quiet|isn't evil|isn't suspicious|isn't proof|"#,
        r"doesn't imply|wouldn't|would not|stop accusing|accused|called|claims? that|said that|",
        r"despite|but|however|even though|if|suspects? me|thinks? i'm|no evidence|no reason)\b"
    )).unwrap()
});

impl Discussion {
    pub(super) fn participation(
        &mut self,
        s: &Statement,
        team: Team,
        sentences: &[&str],
        normalized: &[String],
        flags: &mut Vec<Flag>,
    ) {
        let (lead, quiet) = match team {
            Team::Good => (LEAD_GOOD, QUIET_GOOD),
            Team::Evil => (LEAD_EVIL, QUIET_EVIL),
        };
        for (i, text) in normalized.iter().enumerate() {
            for (cue, tag) in [(&*LEAD, lead), (&*QUIET, quiet)] {
                if !cue.is_match(text) {
                    continue;
                }
                for j in [Some(i), Some(i + 1), i.checked_sub(1)]
                    .into_iter()
                    .flatten()
                {
                    let Some(other) = normalized.get(j) else {
                        continue;
                    };
                    if !CUES.accusation.is_match(other) && !ACCUSE.is_match(other) {
                        continue;
                    }
                    let range = i.min(j)..=i.max(j);
                    let window = normalized[range.clone()].join(" ");
                    let Some(target) = subject(&window, s.to) else {
                        continue;
                    };
                    if target == s.seat
                        || subject(other, s.to).is_some_and(|id| id != target)
                        || subject(text, s.to).is_some_and(|id| id != target)
                        || flags.iter().any(|f| f.target == target && f.tag == tag)
                    {
                        continue;
                    }
                    if normalized[range.clone()].iter().any(|x| {
                        x.ends_with('?') || CUES.dismissal.is_match(x) || REJECT.is_match(x)
                    }) {
                        continue;
                    }
                    let evidence = sentences[range].join(" ");
                    // Use the first accusation as the source. The target need not have spoken.
                    let first = self
                        .accusations
                        .entry((s.seat, target, tag))
                        .or_insert_with(|| (s.event_id, evidence.clone()));
                    flags.push(Flag {
                        tag: tag.into(),
                        target,
                        source_event: first.0,
                        source: first.1.clone(),
                        source_seat: Some(s.seat),
                        evidence,
                        rule_check: None,
                    });
                    break;
                }
            }
        }
    }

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
                source_seat: None,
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
