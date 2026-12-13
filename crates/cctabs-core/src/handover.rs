//! **Handing a conversation from one agent engine to the other** (Fred, 13 Dec 2026: *"ask Codex to look at the
//! transcript from the older session … and vice versa"*). Claude Code cannot resume a Codex conversation, nor Codex a
//! Claude one, so the new session is given a summary the app writes from the old record: what it was asked first, and
//! its last steps (the person's words, what it said, one line per tool call). Tool results are left out and long
//! messages cut, and the file says so, so the new session does not take it for the whole record.
//!
//! Ported unchanged from the monorepo's `decisions/src/handover.rs`.

use crate::transcript::{clip, Engine};

/// One step of the conversation, as the handover shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// `asked` (the person, or whoever typed into the session) | `said` | `tool`
    pub kind: &'static str,
    pub text: String,
}

/// Instructions an engine injects as a user turn (Codex's environment and AGENTS.md, Claude Code's command and
/// reminder blocks) are not the person's words.
fn injected(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with('<')
        || t.starts_with("# AGENTS.md")
        || t.starts_with("Caveat: The messages below")
}

/// **Claude Code's own notices, filed as assistant turns**: a usage limit (`You've hit your …`, `Claude usage limit
/// reached`), an API error. Not what the session said, so a handover written after a limit does not end on the limit
/// line (monorepo `decisions/src/handover.rs`, 13 Dec 2026).
pub fn claude_code_notice(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("You've hit your")
        || t.starts_with("API Error")
        || t.starts_with("Claude usage limit reached")
}

/// The steps one record line holds, in order. Claude Code's own notices ([`claude_code_notice`]) are left out.
pub fn steps_in(engine: Engine, line: &serde_json::Value) -> Vec<Step> {
    let mut out = Vec::new();
    let mut push = |kind: &'static str, text: &str, max: usize| {
        let text = if kind == "tool" {
            clip(text, max)
        } else {
            cut(text, max)
        };
        if !text.trim().is_empty() {
            out.push(Step { kind, text });
        }
    };
    match engine {
        Engine::Claude => {
            if line.get("isSidechain").and_then(|s| s.as_bool()) == Some(true)
                || line.get("isMeta").and_then(|s| s.as_bool()) == Some(true)
            {
                return out;
            }
            let content = line.get("message").and_then(|m| m.get("content"));
            match line.get("type").and_then(|t| t.as_str()) {
                Some("user") => {
                    if let Some(s) = content.and_then(|c| c.as_str()) {
                        if !injected(s) {
                            push("asked", s, ASKED_CHARS);
                        }
                    }
                    for item in content.and_then(|c| c.as_array()).into_iter().flatten() {
                        if item.get("type").and_then(|t| t.as_str()) == Some("text") {
                            let s = item.get("text").and_then(|t| t.as_str()).unwrap_or("");
                            if !injected(s) {
                                push("asked", s, ASKED_CHARS);
                            }
                        }
                    }
                }
                Some("assistant") => {
                    for item in content.and_then(|c| c.as_array()).into_iter().flatten() {
                        match item.get("type").and_then(|t| t.as_str()) {
                            Some("text") => {
                                let s = item.get("text").and_then(|t| t.as_str()).unwrap_or("");
                                if !claude_code_notice(s) {
                                    push("said", s, SAID_CHARS);
                                }
                            }
                            Some("tool_use") => {
                                let name =
                                    item.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                                push(
                                    "tool",
                                    &crate::transcript::tool_line(
                                        name,
                                        item.get("input").unwrap_or(&serde_json::Value::Null),
                                    ),
                                    TOOL_CHARS,
                                );
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        Engine::Codex => {
            if line.get("type").and_then(|t| t.as_str()) != Some("response_item") {
                return out;
            }
            let Some(p) = line.get("payload") else {
                return out;
            };
            match (
                p.get("type").and_then(|t| t.as_str()),
                p.get("role").and_then(|r| r.as_str()),
            ) {
                (Some("message"), Some(role @ ("user" | "assistant"))) => {
                    for item in p
                        .get("content")
                        .and_then(|c| c.as_array())
                        .into_iter()
                        .flatten()
                    {
                        let s = item.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        match (role, item.get("type").and_then(|t| t.as_str())) {
                            ("user", Some("input_text")) if !injected(s) => {
                                push("asked", s, ASKED_CHARS)
                            }
                            ("assistant", Some("output_text")) => push("said", s, SAID_CHARS),
                            _ => {}
                        }
                    }
                }
                (Some("function_call" | "custom_tool_call" | "local_shell_call"), _) => {
                    // The same one line the transcript pane shows.
                    for m in crate::transcript::recent_messages(
                        Engine::Codex,
                        &line.to_string(),
                        4,
                        TOOL_CHARS,
                    ) {
                        push("tool", &m.text, TOOL_CHARS);
                    }
                }
                _ => {}
            }
        }
    }
    out
}

const ASKED_CHARS: usize = 4000;
const SAID_CHARS: usize = 2500;
const TOOL_CHARS: usize = 200;
/// How much of the end of the conversation the handover keeps, in characters (about 12k tokens).
pub const BUDGET_CHARS: usize = 48_000;

/// `text` with its line breaks, at most `max` characters, cut with a note.
fn cut(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let kept: String = t.chars().take(max).collect();
    format!("{kept} … [cut]")
}

/// **The handover file's text**: from the record (`record`, one JSON object per line; a head and a tail joined is
/// fine, an unparsable line is skipped), the engine it came from, why it stopped, and where the full record is.
/// `None` when the record holds no step at all.
pub fn handover_text(
    engine: Engine,
    record: &str,
    why: &str,
    record_path: &str,
    budget: usize,
) -> Option<String> {
    let steps: Vec<Step> = record
        .lines()
        .filter(|l| l.trim_start().starts_with('{'))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .flat_map(|v| steps_in(engine, &v))
        .collect();
    if steps.is_empty() {
        return None;
    }
    let first_ask = steps.iter().position(|s| s.kind == "asked");
    // The newest steps that fit, oldest first; the first ask is shown on its own above them.
    let mut used = 0usize;
    let mut start = steps.len();
    while start > 0 {
        let len = steps[start - 1].text.len() + 16;
        if used + len > budget {
            break;
        }
        used += len;
        start -= 1;
    }
    let from = match engine {
        Engine::Claude => "Claude Code",
        Engine::Codex => "Codex",
    };
    let mut out = format!(
        "# Handover from an earlier {from} session\n\n\
         The app wrote this from the record of a {from} session that stopped ({why}), so that you can carry on its \
         work. It is a summary, not the whole record: tool results are left out and long messages are cut. The full \
         record is `{record_path}`; read parts of it if you need something this leaves out.\n"
    );
    if let Some(i) = first_ask.filter(|i| *i < start) {
        out.push_str("\n## What it was asked first\n\n");
        out.push_str(&quote(&steps[i].text));
        out.push('\n');
    }
    if start > 0 {
        out.push_str(&format!(
            "\n## Its last {} steps, oldest first ({} earlier ones left out)\n\n",
            steps.len() - start,
            start
        ));
    } else {
        out.push_str("\n## The whole conversation, oldest first\n\n");
    }
    for s in &steps[start..] {
        match s.kind {
            "asked" => out.push_str(&format!("**Asked:**\n{}\n\n", quote(&s.text))),
            "said" => out.push_str(&format!("**Said:** {}\n\n", s.text)),
            _ => out.push_str(&format!("- {}\n", s.text)),
        }
    }
    Some(out)
}

fn quote(text: &str) -> String {
    text.lines()
        .map(|l| format!("> {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// **The words the new session starts with**: read the handover, then carry on; its own way of saying it is done
/// still holds (the app adds it as for any session).
pub fn takeover_prompt(handover_path: &str, from_codex: bool) -> String {
    let from = if from_codex { "Codex" } else { "Claude Code" };
    format!(
        "You are taking over work from an earlier {from} session that stopped. Read `{handover_path}` first: it is a \
         summary of that conversation (what it was asked, what it said, the tools it ran), not the whole record. Then \
         check the current state of the files it worked on rather than trusting the summary, and carry on with what \
         was left unfinished. If the work was already finished, say so and stop."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claude_record_hands_over_the_persons_words_what_it_said_and_one_line_per_tool() {
        let rec = [
            r#"{"type":"user","message":{"content":"<system-reminder>skills</system-reminder>"}}"#,
            r#"{"type":"user","message":{"content":"Write the launch post for the new app"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reading the brief."},{"type":"tool_use","name":"Read","input":{"file_path":"/v/brief.md"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"secret file contents"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"helper chatter"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"text","text":"Make it shorter"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Shorter now: three lines."}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"You've hit your limit · resets 5pm"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"API Error: 529 overloaded"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Claude usage limit reached. Your limit will reset at 5pm."}]}}"#,
            "not json",
        ]
        .join("\n");
        let h = handover_text(
            Engine::Claude,
            &rec,
            "its account reached a usage limit",
            "/r.jsonl",
            BUDGET_CHARS,
        )
        .unwrap();
        assert!(h.starts_with("# Handover from an earlier Claude Code session"));
        assert!(h.contains("> Write the launch post for the new app"));
        assert!(h.contains("**Said:** Reading the brief."));
        assert!(h.contains("- Read: /v/brief.md"));
        assert!(h.contains("> Make it shorter"));
        assert!(
            !h.contains("secret file contents")
                && !h.contains("helper chatter")
                && !h.contains("skills")
        );
        assert!(h.contains("`/r.jsonl`"));
        // Claude Code's own limit notices and API errors are not what the session said.
        assert!(h.contains("**Said:** Shorter now: three lines."));
        assert!(
            !h.contains("You've hit your")
                && !h.contains("API Error")
                && !h.contains("usage limit reached"),
            "{h}"
        );
        assert!(
            claude_code_notice("  You've hit your weekly limit")
                && !claude_code_notice("I hit an API Error earlier")
        );
    }

    #[test]
    fn a_codex_record_hands_over_too_and_a_long_one_keeps_its_first_ask_and_newest_steps() {
        let mut lines = vec![
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>cwd</environment_context>"}]}}"#.to_string(),
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Fix the failing test"}]}}"#.to_string(),
        ];
        for i in 0..200 {
            lines.push(format!(r#"{{"type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"step {i} {}"}}]}}}}"#, "x".repeat(400)));
        }
        lines.push(r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"cargo\",\"test\"]}"}}"#.to_string());
        let h = handover_text(
            Engine::Codex,
            &lines.join("\n"),
            "stopped",
            "/c.jsonl",
            20_000,
        )
        .unwrap();
        assert!(h.contains("## What it was asked first\n\n> Fix the failing test"));
        assert!(h.contains("earlier ones left out"));
        assert!(h.contains("step 199") && !h.contains("step 0 "));
        assert!(h.contains("- shell: cargo test"));
        assert!(!h.contains("environment_context"));
        assert!(handover_text(Engine::Codex, "{}\n", "x", "/c", 100).is_none());
    }
}
