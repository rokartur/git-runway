use serde::{Deserialize, Serialize};

pub const MAX_CARD_BYTES: usize = 2048;

/// Why an item did not land, sized for an agent's context window.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Card {
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub summary: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    /// The targets or files the gate itself reported as failed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub on_top_of: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tail: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub log: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tested: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub fix: String,
}

/// Shrinks the card until its JSON fits MAX_CARD_BYTES: the log tail goes first, `fix` last.
pub fn bounded(mut card: Card) -> Card {
    loop {
        let size = serde_json::to_string(&card).map_or(0, |json| json.len());
        if size <= MAX_CARD_BYTES {
            return card;
        }
        let cut = size - MAX_CARD_BYTES + 8;
        if !card.tail.is_empty() {
            card.tail = keep_end(&card.tail, card.tail.len().saturating_sub(cut));
        } else if card.files.len() + card.targets.len() + card.failed.len() + card.on_top_of.len() > 0 {
            card.files.truncate(card.files.len() / 2);
            card.targets.truncate(card.targets.len() / 2);
            card.failed.truncate(card.failed.len() / 2);
            card.on_top_of.truncate(card.on_top_of.len() / 2);
        } else if !card.summary.is_empty() {
            card.summary = keep_start(&card.summary, card.summary.len().saturating_sub(cut));
        } else {
            card.log.clear();
            card.fix.clear();
            return card;
        }
    }
}

/// Gate output as an agent should read it: no color codes, no progress rewrites, no blank lines.
pub fn clean_tail(raw: &str) -> String {
    let plain = strip_ansi(raw);
    let lines: Vec<&str> = plain
        .lines()
        .map(|line| line.rsplit('\r').next().unwrap_or(line).trim_end())
        .filter(|line| !line.is_empty())
        .collect();
    lines.join("\n")
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    out
}

fn keep_end(text: &str, max: usize) -> String {
    let mut start = text.len() - max.min(text.len());
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

fn keep_start(text: &str, max: usize) -> String {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_json_never_exceeds_the_limit() {
        let card = Card {
            reason: "gate_failed".into(),
            summary: "ż".repeat(900),
            tail: "łódź \"quoted\"\n\u{1}".repeat(2000),
            files: (0..200).map(|n| format!("src/file{n}.rs")).collect(),
            fix: "git airfield submit --wait".into(),
            ..Default::default()
        };
        let small = bounded(card);
        assert!(serde_json::to_string(&small).unwrap().len() <= MAX_CARD_BYTES);
        assert_eq!(small.fix, "git airfield submit --wait");
        assert_eq!(small.reason, "gate_failed");
    }

    #[test]
    fn short_card_is_untouched() {
        let card = Card { reason: "conflict".into(), tail: "error: boom".into(), ..Default::default() };
        assert_eq!(bounded(card.clone()), card);
    }

    #[test]
    fn tail_keeps_the_end_of_the_output() {
        let card = Card { tail: format!("{}THE END", "x".repeat(5000)), ..Default::default() };
        assert!(bounded(card).tail.ends_with("THE END"));
    }

    #[test]
    fn clean_tail_drops_color_progress_and_blank_lines() {
        let raw = "\x1b[31merror\x1b[0m: boom\n\n10%\r50%\r100% done\n";
        assert_eq!(clean_tail(raw), "error: boom\n100% done");
    }
}
