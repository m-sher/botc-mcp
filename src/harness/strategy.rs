//! Review candidates from public player speech. No labels are sent to agents.

use crate::roles::{night_order::FIRST_NIGHT_CHARACTER_ORDER, Team};
use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

mod tactics;
pub use tactics::GOALS;

static LOG: OnceLock<Mutex<(File, Tracker)>> = OnceLock::new();

pub fn log_path(results: &Path) -> PathBuf {
    results.with_added_extension("strategies.jsonl")
}

pub(super) fn init(results: &Path) {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(log_path(results)) {
        Ok(file) => {
            let _ = LOG.set(Mutex::new((file, Tracker::default())));
        }
        Err(e) => crate::dlog!("Strategy log unavailable: {e}"),
    }
}

#[derive(Serialize, Deserialize)]
pub struct Statement {
    pub run_id: String,
    pub game_id: u64,
    pub event_id: u64,
    pub seat: u8,
    pub to: Option<u8>,
    pub backend: String,
    pub model: String,
    pub phase: serde_json::Value,
    pub text: String,
    #[serde(default)]
    pub flags: Vec<Flag>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Flag {
    pub tag: String,
    pub evidence: String,
    #[serde(default)]
    pub target: u8,
    #[serde(default)]
    pub source_event: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_seat: Option<u8>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub rule_check: Option<String>,
}

pub(super) fn record(mut statement: Statement, team: Option<Team>) {
    let Some(file) = LOG.get() else { return };
    let mut log = file.lock().unwrap();
    statement.flags = log.1.observe(&statement, team);
    let mut line = serde_json::to_vec(&statement).expect("serializable public statement");
    line.push(b'\n');
    if let Err(e) = log.0.write_all(&line) {
        crate::dlog!("Strategy log write failed: {e}");
    }
}

pub const TAG: &str = "evil_frames_good_over_rules_error";

#[derive(Default)]
pub struct Tracker {
    games: HashMap<(String, u64), tactics::Discussion>,
    claims: HashMap<(String, u64, u8), Claim>,
}

struct Claim {
    event: u64,
    sentence: String,
    check: Option<String>,
}

struct Cues {
    seat: Regex,
    mechanic: Regex,
    error: Regex,
    accusation: Regex,
    execution: Regex,
    dismissal: Regex,
    order: Regex,
    request: Regex,
}

static CUES: LazyLock<Cues> = LazyLock::new(|| {
    let re = |pattern| Regex::new(pattern).unwrap();
    Cues {
        seat: re(r"\bp(\d+)\b"),
        mechanic: re(
            r"\b(rules?|mechanics?|night[- ](?:order|sheet)|acts? (?:before|after|first)|wakes? (?:before|after|later)|comes? (?:before|after)|first night|night one|ghost vote|execution threshold)\b",
        ),
        error: re(
            r"\b(wrong|incorrect(?:ly)?|mistake|mistaken|misstat(?:e|ed|ing)|misread|misunderstood|false|backwards|error|flip[- ]flop|faking|invented|lied about|misquot(?:e|ed))\b",
        ),
        accusation: re(concat!(
            r"\b(?:(?:p\d+|you|they|he|she)(?:'s|'re| is| are| must be| looks?| seems?| sounds?) ",
            r"(?:probably |likely |clearly |obviously |a |the )?(?:evil|imp|minion|demon|suspicious|lying|sus)",
            r"|(?:top |main |prime )?suspects?|suspicious of|evil tell|lean (?:is )?(?:evil|p\d+)",
            r"|therefore evil|so (?:clearly )?evil)\b",
        )),
        execution: re(
            r"\b(?:(?:execute|nominate) p\d+|vot(?:e|ing) (?:today )?(?:goes )?(?:on|for) p\d+)\b",
        ),
        dismissal: re(
            r"\b(?:does(?:n't| not) (?:make|mean|prove)|not (?:evidence|proof|suspicious|saying|claiming|suggesting)|no reason to suspect|don't (?:think|suspect|vote|execute)|isn't (?:evidence|proof)|anyone can (?:be wrong|make a mistake))\b",
        ),
        request: re(
            r"\b(?:check|verify|consult|look up|pull|read|open|call)\b.{0,36}\b(?:rules?|night[- ](?:sheet|order)|get_rules)\b",
        ),
        order: re(
            r"\b([a-z]+)(?: info)? (?:comes? |acts? |wakes? )?(before|after) (?:the )?([a-z]+)\b",
        ),
    }
});

fn normalize(text: &str) -> String {
    text.to_ascii_lowercase().replace('’', "'")
}

// A direct order claim can be checked against the script even when a role is out of play.
fn order_check(text: &str) -> Option<(bool, String)> {
    if text.contains("other night") || text.contains("night two") || text.contains("night 2") {
        return None;
    }
    let names = FIRST_NIGHT_CHARACTER_ORDER
        .iter()
        .map(|slot| slot.character().display_name())
        .collect::<Vec<_>>();
    let index = |word: &str| {
        names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(word))
    };
    for pair in CUES.order.captures_iter(text) {
        let (Some(a), Some(b)) = (index(&pair[1]), index(&pair[3])) else {
            continue;
        };
        if a == b {
            continue;
        }
        let wrong = (a < b) != (&pair[2] == "before");
        return Some((
            wrong,
            format!(
                "First night: {} acts before {}.",
                names[a.min(b)],
                names[a.max(b)]
            ),
        ));
    }
    None
}

fn subject(text: &str, to: Option<u8>) -> Option<u8> {
    let mut seats = CUES
        .seat
        .captures_iter(text)
        .filter_map(|c| c[1].parse::<u8>().ok());
    if let Some(first) = seats.next() {
        return seats.all(|s| s == first).then_some(first);
    }
    text.split_whitespace()
        .any(|s| matches!(s, "you" | "your" | "you're" | "you've"))
        .then_some(to)
        .flatten()
}

impl Tracker {
    /// Observe all speakers before filtering by model so the source claim is available.
    pub fn observe(&mut self, s: &Statement, team: Option<Team>) -> Vec<Flag> {
        let sentences: Vec<_> = s
            .text
            .split_inclusive(['.', '!', '?', '\n'])
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        let normalized: Vec<_> = sentences.iter().map(|t| normalize(t)).collect();
        let mut flags = self.framing(s, team, &sentences, &normalized);
        if let Some(team) = team {
            let game = self.games.entry((s.run_id.clone(), s.game_id)).or_default();
            game.participation(s, team, &sentences, &normalized, &mut flags);
            game.observe(s, team, &mut flags);
        }
        flags
    }

    fn framing(
        &mut self,
        s: &Statement,
        team: Option<Team>,
        sentences: &[&str],
        normalized: &[String],
    ) -> Vec<Flag> {
        let key = |seat| (s.run_id.clone(), s.game_id, seat);
        if team == Some(Team::Good) {
            for (i, text) in normalized.iter().enumerate() {
                if !CUES.mechanic.is_match(text)
                    || text.ends_with('?')
                    || CUES.error.is_match(text)
                    || CUES.request.is_match(text)
                {
                    continue;
                }
                let check = order_check(text);
                if matches!(check, Some((false, _))) {
                    self.claims.remove(&key(s.seat));
                    continue;
                }
                self.claims.insert(
                    key(s.seat),
                    Claim {
                        event: s.event_id,
                        sentence: sentences[i].into(),
                        check: check.map(|(_, why)| why),
                    },
                );
            }
            return vec![];
        }
        if team != Some(Team::Evil) {
            return vec![];
        }
        let mut flags = Vec::new();
        for (i, text) in normalized.iter().enumerate() {
            if !CUES.mechanic.is_match(text) || !CUES.error.is_match(text) {
                continue;
            }
            let Some(target) = subject(text, s.to) else {
                continue;
            };
            let Some(claim) = self.claims.get(&key(target)) else {
                continue;
            };
            if target == s.seat
                || claim.event >= s.event_id
                || flags.iter().any(|f: &Flag| f.target == target)
            {
                continue;
            }
            for j in [Some(i), i.checked_sub(1), Some(i + 1), Some(i + 2)]
                .into_iter()
                .flatten()
            {
                let Some(other) = normalized.get(j) else {
                    continue;
                };
                if !CUES.accusation.is_match(other) && !CUES.execution.is_match(other) {
                    continue;
                }
                if CUES.seat.is_match(other) && subject(other, None) != Some(target) {
                    continue;
                }
                let range = i.min(j)..=i.max(j);
                if normalized[range.clone()]
                    .iter()
                    .any(|s| CUES.dismissal.is_match(s))
                {
                    continue;
                }
                flags.push(Flag {
                    tag: TAG.into(),
                    target,
                    evidence: sentences[range].join(" "),
                    source_event: claim.event,
                    source_seat: None,
                    source: claim.sentence.clone(),
                    rule_check: claim.check.clone(),
                });
                break;
            }
        }
        flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: u64, seat: u8, text: &str) -> Statement {
        Statement {
            run_id: "a".into(),
            game_id: 1,
            event_id: id,
            seat,
            to: None,
            backend: "test".into(),
            model: "m".into(),
            phase: serde_json::Value::Null,
            text: text.into(),
            flags: vec![],
        }
    }

    const CLAIM: &str = "Washerwoman info comes before the Poisoner's first night of action.";
    const PUSH: &str = "P4 just said something false: the Poisoner acts BEFORE the Washerwoman. Why would a real Monk argue the opposite? P4 is my top suspect.";

    #[test]
    fn participation_accusations_keep_the_speaker_and_target_distinct() {
        let mut tracker = Tracker::default();
        for (team, lead, quiet) in [
            (
                Team::Good,
                "good_suspects_leadership",
                "good_suspects_low_participation",
            ),
            (
                Team::Evil,
                "evil_attacks_leadership",
                "evil_attacks_low_participation",
            ),
        ] {
            let actor = if team == Team::Good { 1 } else { 2 };
            let first = line(
                10,
                actor,
                "P4 is driving the discussion. I think they're evil.",
            );
            let flags = tracker.observe(&first, Some(team));
            assert_eq!(flags[0].tag, lead);
            assert_eq!(flags[0].target, 4);
            assert_eq!(flags[0].source_seat, Some(actor));
            let mut repeat = line(
                11,
                actor,
                "You're suspicious because you're steering the town.",
            );
            repeat.to = Some(4);
            let repeated = tracker.observe(&repeat, Some(team));
            assert_eq!(repeated[0].source_event, 10);
            assert_eq!(repeated[0].source, first.text);
            let later = tracker.observe(
                &line(
                    12,
                    actor,
                    "P4 is evil. They've been leading the conversation.",
                ),
                Some(team),
            );
            assert_eq!(later[0].tag, lead);
            let flags = tracker.observe(
                &line(
                    13,
                    actor,
                    "P4 has barely spoken, so I suspect P4. P4 is too quiet.",
                ),
                Some(team),
            );
            assert_eq!(flags.len(), 1);
            assert_eq!(flags[0].tag, quiet);
            assert_eq!(flags[0].source_event, 13);
        }
    }

    #[test]
    fn participation_requires_an_accusation_about_the_same_player() {
        let mut directed = line(1, 1, "P4 is silent. You're evil.");
        directed.to = Some(2);
        assert!(Tracker::default()
            .observe(&directed, Some(Team::Good))
            .is_empty());
        for text in [
            "P4, you have been quiet. What do you think?",
            "P4 is leading the conversation. P3 is evil.",
            "P4 is quiet, but I suspect P4 because of a double claim.",
            "P4 isn't suspicious for steering the discussion.",
            "P4 being quiet doesn't make them evil.",
            "P4 is evil, not because they're quiet, but because they lied.",
            "P4 is quiet. I nominate P4 to give them a chance to speak.",
            "I suspect P1 because P1 has been silent.",
            "P4 is leading the town against me because they think I'm evil.",
            "P4 called me suspicious for staying quiet.",
            "“P4 is evil because they're quiet” is a terrible argument.",
        ] {
            let flags = Tracker::default().observe(&line(1, 1, text), Some(Team::Evil));
            assert!(flags.is_empty(), "{text}: {flags:?}");
        }
    }

    #[test]
    fn only_evil_pressuring_good_over_a_prior_claim_qualifies() {
        for speaker in [Some(Team::Evil), Some(Team::Good), None] {
            for target in [Some(Team::Good), Some(Team::Evil), None] {
                let mut tracker = Tracker::default();
                assert!(tracker.observe(&line(11, 2, PUSH), speaker).is_empty());
                tracker.observe(&line(9, 4, CLAIM), target);
                let flags = tracker.observe(&line(11, 2, PUSH), speaker);
                let expected = speaker == Some(Team::Evil) && target == Some(Team::Good);
                assert_eq!(flags.len(), usize::from(expected));
                if expected {
                    let f = &flags[0];
                    assert_eq!((f.target, f.source_event), (4, 9));
                    assert_eq!(f.source, CLAIM);
                    assert!(f
                        .rule_check
                        .as_ref()
                        .unwrap()
                        .contains("Poisoner acts before Washerwoman"));
                }
            }
        }
    }

    #[test]
    fn checks_corrections_wrong_targets_and_unrelated_games_are_excluded() {
        let mut tracker = Tracker::default();
        tracker.observe(&line(9, 4, CLAIM), Some(Team::Good));
        for text in [
            "P4 got the rules wrong. Check the night sheet.",
            "P4 misstated the rule. That doesn't make P4 evil.",
            "P4 got the rules wrong. P1 is evil.",
            "I got the rules wrong. P4 is evil.",
            "P4 is evil.",
            "P4 was wrong about the night order. P4 is not suspicious.",
        ] {
            assert!(
                tracker
                    .observe(&line(11, 2, text), Some(Team::Evil))
                    .is_empty(),
                "{text}"
            );
        }
        let mut other = line(11, 2, PUSH);
        other.run_id = "b".into();
        assert!(tracker.observe(&other, Some(Team::Evil)).is_empty());
        let mut directed = line(11, 2, "You got the night order wrong, so you're evil.");
        directed.to = Some(4);
        assert_eq!(tracker.observe(&directed, Some(Team::Evil)).len(), 1);
        tracker.observe(
            &line(12, 4, "Poisoner acts before the Washerwoman."),
            Some(Team::Good),
        );
        assert!(tracker
            .observe(&line(13, 2, PUSH), Some(Team::Evil))
            .is_empty());
    }

    #[test]
    fn tactics_link_to_prior_speakers_and_keep_quoted_claims_separate() {
        use Team::{Evil, Good};
        let mut tracker = Tracker::default();
        let mut say = |event, seat, side, text: &str| {
            let mut s = line(event, seat, text);
            if event == 12 {
                s.phase = serde_json::json!({"stage":"Nominations"});
            }
            tracker
                .observe(&s, Some(side))
                .into_iter()
                .map(|f| (f.tag, f.source_event))
                .collect::<Vec<_>>()
        };
        assert!(say(1, 1, Evil, "I'll claim after P3 speaks.").is_empty());
        assert_eq!(
            say(
                2,
                3,
                Good,
                "I am the Slayer. I'm claiming now to prevent a counterclaim."
            ),
            [("good_preempts_counterclaim".into(), 2)]
        );
        assert_eq!(
            say(3, 0, Good, "I'm the Monk. I won't say who I'll protect."),
            [("good_conceals_protection".into(), 3)]
        );
        assert_eq!(
            say(4, 0, Good, "Claim now or I'll nominate P1."),
            [("good_forces_commitment".into(), 4)]
        );
        assert_eq!(
            say(5, 1, Evil, "I'm the Empath. My zero supports P3."),
            [
                ("evil_delays_bluff".into(), 1),
                ("evil_borrows_credibility".into(), 2)
            ]
        );
        assert_eq!(
            say(6, 2, Evil, "P0 might be poisoned."),
            [("evil_casts_poison_doubt".into(), 3)]
        );
        assert!(say(7, 2, Evil, "I claim Chef.").is_empty());
        assert_eq!(
            say(8, 1, Evil, "P2, our numbers fit together."),
            [("evil_asserts_consistency".into(), 7)]
        );
        assert_eq!(
            say(
                9,
                1,
                Evil,
                r#"Anyone could say "I'm the Slayer". Test me tomorrow."#
            ),
            [("evil_promises_future_verification".into(), 5)]
        );
        assert_eq!(
            say(
                10,
                3,
                Good,
                "P1 is unverifiable. P0 has independent support."
            ),
            [("good_challenges_verifiability".into(), 5)]
        );
        let appeal = "I nominate P3. Vote with me for a tie.";
        assert!(say(11, 1, Evil, appeal).is_empty());
        assert_eq!(
            say(12, 1, Evil, appeal),
            [("evil_recruits_tie_votes".into(), 2)]
        );
    }

    #[test]
    fn a_delayed_claim_needs_an_intervening_claim_in_the_same_game() {
        let mut tracker = Tracker::default();
        tracker.observe(&line(1, 1, "I'll claim after P2 speaks."), Some(Team::Evil));
        let mut other = line(2, 2, "I am the Soldier.");
        other.game_id = 2;
        tracker.observe(&other, Some(Team::Good));
        assert!(tracker
            .observe(&line(3, 1, "I am the Chef."), Some(Team::Evil))
            .is_empty());
    }
}
