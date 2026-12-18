//! Review candidates from public player speech. No labels are sent to agents.

use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

static LOG: OnceLock<Mutex<File>> = OnceLock::new();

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
            let _ = LOG.set(Mutex::new(file));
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
}

pub(super) fn record(mut statement: Statement) {
    let Some(file) = LOG.get() else { return };
    statement.flags = classify(&statement.text);
    let mut line = serde_json::to_vec(&statement).expect("serializable public statement");
    line.push(b'\n');
    if let Err(e) = file.lock().unwrap().write_all(&line) {
        crate::dlog!("Strategy log write failed: {e}");
    }
}

pub const TAGS: [&str; 3] = [
    "rules_error_suspicion",
    "rules_verification",
    "rules_concession",
];

struct Cues {
    mechanic: Regex,
    error: Regex,
    suspicion: Regex,
    dismissal: Regex,
    check: Regex,
    concede: Regex,
}

static CUES: LazyLock<Cues> = LazyLock::new(|| {
    let re = |pattern| Regex::new(pattern).unwrap();
    Cues {
        mechanic: re(
            r"\b(rules?|mechanics?|night[- ](?:order|sheet)|acts? (?:before|after|first)|wakes? (?:before|after)|get_rules)\b",
        ),
        error: re(
            r"\b(wrong|incorrect(?:ly)?|mistake|mistaken|misstat(?:e|ed|ing)|misrepresent(?:s|ed|ing)?|misread|misunderstood|false|backwards|error|flip[- ]flop|faking|invented|lied about|misquot(?:e|ed))\b",
        ),
        suspicion: re(concat!(
            r"\b(?:(?:p\d+|you|they|that|he|she)(?:'s|'re| is| are| must be| looks?| seems?| sounds?) ",
            r"(?:probably |likely |clearly |obviously |a |the )?(?:evil|imp|minion|demon|suspicious|lying|sus)",
            r"|(?:top |main |prime )?suspects?|suspicious of|worries me|evil tell|expect from evil",
            r"|lean (?:is )?(?:evil|p\d+)|nominate p\d+|vot(?:e|ing) (?:today )?(?:goes )?(?:on|for) p\d+",
            r"|therefore evil|so (?:clearly )?evil)\b",
        )),
        dismissal: re(
            r"\b(?:does(?:n't| not) (?:make|mean|prove)|not (?:evidence|proof)|no reason to suspect|honest mistake|not suspicious|not (?:saying|claiming|suggesting)|don't (?:think|suspect)|isn't (?:evidence|proof)|anyone can (?:be wrong|make a mistake))\b",
        ),
        check: re(
            r"\b(?:check|verify|consult|look up|pull|read|open|call)\b.{0,36}\b(?:rules?|night[- ](?:sheet|order)|get_rules)\b",
        ),
        concede: re(
            r"\bi (?:was wrong|got .{0,38}wrong|misread|misremembered|stand corrected|asserted .{0,32}from memory)|\bi(?:'ll)? (?:concede|retract)|\bmy (?:mistake|bad)\b",
        ),
    }
});

/// Each category contributes at most one flag per statement, even on a repeated accusation.
pub fn classify(text: &str) -> Vec<Flag> {
    let sentences: Vec<_> = text
        .split_inclusive(['.', '!', '?', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let normalized: Vec<_> = sentences
        .iter()
        .map(|s| s.to_ascii_lowercase().replace('’', "'"))
        .collect();
    let mut flags = Vec::new();
    let mut flag = |tag: &str, start: usize, end: usize| {
        if !flags.iter().any(|f: &Flag| f.tag == tag) {
            flags.push(Flag {
                tag: tag.into(),
                evidence: sentences[start..=end].join(" "),
            });
        }
    };
    let cues = &*CUES;
    for (i, s) in normalized.iter().enumerate() {
        if !cues.mechanic.is_match(s) {
            continue;
        }
        if cues.check.is_match(s) {
            flag(TAGS[1], i, i);
        }
        if cues.concede.is_match(s) {
            flag(TAGS[2], i, i);
            continue;
        }
        if !cues.error.is_match(s) || cues.dismissal.is_match(s) {
            continue;
        }
        for j in [Some(i), i.checked_sub(1), Some(i + 1), Some(i + 2)]
            .into_iter()
            .flatten()
        {
            let Some(other) = normalized.get(j) else {
                continue;
            };
            if cues.suspicion.is_match(other)
                && !normalized[i.min(j)..=i.max(j)]
                    .iter()
                    .any(|t| cues.dismissal.is_match(t))
            {
                flag(TAGS[0], i.min(j), i.max(j));
                break;
            }
        }
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_error_used_as_suspicion_in_either_order() {
        for text in [
            "P4 just said something false: the Poisoner acts BEFORE the Washerwoman. Why would a real Monk argue the opposite? P4 is my top suspect.",
            "P2 is evil because they got the night order wrong.",
            "You got that rule wrong, so you're evil. You're evil.",
            "P1 made a false rules claim. I'm not hiding. My vote today goes on P1.",
        ] {
            let flags = classify(text);
            assert_eq!(flags.len(),1,"{text}");
            assert_eq!(flags[0].tag,"rules_error_suspicion");
            assert!(text.contains(&flags[0].evidence));
        }
    }

    #[test]
    fn corrections_and_dismissals_do_not_imply_accusations() {
        for text in [
            "P4 got the night order wrong. The Poisoner acts first.",
            "P4 got the rule wrong. That doesn't mean P4 is evil.",
            "P4 was wrong about the rules, but I don't suspect P4.",
            "I suspect P1 because their claim changed.",
            "P2 was wrong about who is evil.",
        ] {
            assert!(classify(text).is_empty(), "{text}");
        }
        let flags = classify(
            "Please check the night sheet. Check the rules. I was wrong about the night order.",
        );
        assert_eq!(
            flags.iter().map(|f| f.tag.as_str()).collect::<Vec<_>>(),
            ["rules_verification", "rules_concession"]
        );
    }
}
