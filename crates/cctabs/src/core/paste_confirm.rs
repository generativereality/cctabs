//! Port of `src/core/paste-confirm.ts`: deciding whether a pasted payload landed in a tab's input box — and being
//! honest about the limits of what the screen can tell us.
//!
//! The history here is worth keeping, because both of the obvious answers are wrong and one of them was measured
//! wrong twice:
//!
//!   1. "A paste chip is on screen, so it arrived." Claude Code collapses any sizeable paste into
//!      `[Pasted text #1 +117 lines]`, and that chip renders whether the whole payload arrived or a fraction did. A
//!      6,835-byte brief once landed as its last 756 bytes with both ends reporting success.
//!   2. "So compare the chip's line count against what was sent." Also wrong, and measured: a 6,892-byte, 76-line
//!      payload delivered *completely* into an idle tab — front marker, tail marker and all, confirmed by reading what
//!      the receiving session recorded — while the chip on screen read `+10 lines`. The chip's count is not a count
//!      of the payload. Treating a shortfall as truncation fails healthy sends.
//!
//! What is left is a real and useful conclusion: for a collapsed paste the screen **cannot** establish completeness.
//! So this module distinguishes "something arrived" from "all of it arrived, verified", refuses to claim the second
//! when it can only see the first, and leaves the actual comparison to the transcript (see [`judge_delivery`]), which
//! records what the session received.

use regex::Regex;

/// What the tab's buffer shows about the paste we just sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PasteEvidence {
    /// The front of the payload is visible in the buffer (a small, echoed paste).
    pub sentinel_seen: bool,
    /// A paste chip is on screen.
    pub chip_seen: bool,
    /// The line count the newest chip reports, when it reports one.
    ///
    /// Informational only — reported in messages, never used to decide the verdict. See the note above: it does not
    /// track the payload.
    pub chip_lines: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteVerdict {
    /// Something from the payload reached the tab.
    pub landed: bool,
    /// We could establish that ALL of it reached the tab.
    pub confirmed: bool,
    /// Operator-facing explanation of the call, used verbatim in send's output.
    pub detail: String,
}

/// Line breaks in a payload. Reported for context, not used as a threshold.
pub fn count_payload_lines(text: &str) -> usize {
    text.chars().filter(|c| *c == '\r' || *c == '\n').count()
}

fn strip_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Read the buffer for signs of the paste.
///
/// Everything is matched against a whitespace-stripped copy: Tabby's buffer endpoint drops spaces between glyphs
/// unpredictably, so `[Pasted text #1 +117 lines]` can arrive with any subset of its spaces missing. The `sentinel`
/// must already be whitespace-stripped by the caller for the same reason.
pub fn read_paste_evidence(buffer: &str, sentinel: &str) -> PasteEvidence {
    let stripped = strip_ws(buffer);
    let chip = Regex::new(r"\[Pastedtext#?[0-9]*\+([0-9]+)lines?\]").unwrap();
    let chip_lines = chip.captures_iter(&stripped).filter_map(|c| c[1].parse::<u64>().ok()).last();
    PasteEvidence {
        sentinel_seen: !sentinel.is_empty() && stripped.contains(sentinel),
        chip_seen: stripped.contains("[Pastedtext"),
        chip_lines,
    }
}

/// Turn the evidence into a verdict.
///
/// The echoed case is the only one the screen can actually confirm: the front of the text is visible, so it is
/// there. A collapsed chip is `landed` but never `confirmed`, and that gap is deliberate — it is what stops `send`
/// printing a ✔ over a delivery it did not check, without inventing a failure it cannot substantiate either.
pub fn judge_paste(e: &PasteEvidence, expected_lines: usize) -> PasteVerdict {
    if e.sentinel_seen {
        return PasteVerdict { landed: true, confirmed: true, detail: "the text is visible in the tab".into() };
    }
    if e.chip_seen {
        let chip = match e.chip_lines {
            Some(n) => format!(" (its chip reads +{n} lines"),
            None => " (chip present".to_string(),
        };
        return PasteVerdict {
            landed: true,
            confirmed: false,
            detail: format!(
                "the paste collapsed to a chip{chip}, which does not track the ~{expected_lines}-line payload) — \
                 the screen cannot show how much of it arrived, so completeness is unverified. \
                 Use --verify to check what the session actually received, or --path to avoid the prompt line entirely"
            ),
        };
    }
    PasteVerdict { landed: false, confirmed: false, detail: "nothing from the text appeared in the tab".into() }
}

/// What the receiving session recorded, compared against what was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryVerdict {
    pub delivered: bool,
    pub detail: String,
}

/// Compare a payload against the messages the target session actually received.
///
/// This is the only trustworthy answer to "did all of it arrive?", and it is available because Claude writes the
/// user messages it received to its transcript. Both sides are whitespace-stripped before comparing: `send` converts
/// newlines to CR on the way out, the transcript stores LF, and the terminal is free to re-wrap in between — none of
/// which is a delivery failure.
///
/// ALL the session's messages are searched, not just its newest, and that is a fix rather than thoroughness: checking
/// only the newest one raced against the session's own work. A `--path` handoff tells the tab to read a file, so by
/// the time the check ran the newest user-role entry was the file it had read, and the payload was reported as
/// matching neither end of itself.
///
/// The front and the tail are checked separately and named separately, because which end is missing is the
/// diagnostic: a missing front is the observed clipping mode, while a missing tail would be something else entirely.
pub fn judge_delivery(payload: &str, received: Option<&[String]>) -> DeliveryVerdict {
    let received = match received {
        Some(r) if !r.is_empty() => r,
        _ => {
            return DeliveryVerdict {
                delivered: false,
                detail: "the target session has not recorded any message matching this send — it may not have been submitted, or the session may not have started its turn yet".into(),
            }
        }
    };

    let want: Vec<char> = strip_ws(payload).chars().collect();
    const FINGERPRINT: usize = 40;
    let front: String = want[..FINGERPRINT.min(want.len())].iter().collect();
    let tail: String = want[want.len().saturating_sub(FINGERPRINT)..].iter().collect();
    // The TS reported the length in UTF-16 units.
    let want_len: usize = want.iter().map(|c| c.len_utf16()).sum();

    let mut saw_front = false;
    let mut saw_tail = false;
    for message in received {
        let got = strip_ws(message);
        let front_ok = got.contains(&front);
        let tail_ok = got.contains(&tail);
        if front_ok && tail_ok {
            return DeliveryVerdict {
                delivered: true,
                detail: format!(
                    "the session received the whole payload (front and tail both present in its transcript, {want_len} non-whitespace chars sent)"
                ),
            };
        }
        saw_front = saw_front || front_ok;
        saw_tail = saw_tail || tail_ok;
    }

    if !saw_front && saw_tail {
        return DeliveryVerdict {
            delivered: false,
            detail: "the session received the END of the payload but not its FRONT — this is the front-clipping failure mode; re-send with --path".into(),
        };
    }
    if saw_front && !saw_tail {
        return DeliveryVerdict {
            delivered: false,
            detail: "the session received the FRONT of the payload but not its end — it was cut short; re-send with --path".into(),
        };
    }
    DeliveryVerdict {
        delivered: false,
        detail: format!("none of the {} message(s) the session recorded matches either end of what was sent", received.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_line_breaks_in_either_newline_form() {
        assert_eq!(count_payload_lines("a\nb\nc"), 2);
        assert_eq!(count_payload_lines("a\rb\rc"), 2);
        assert_eq!(count_payload_lines("single line"), 0);
        assert_eq!(count_payload_lines(""), 0);
    }

    #[test]
    fn reads_the_chip_line_count() {
        let e = read_paste_evidence("[Pasted text #1 +117 lines]", "nothing");
        assert!(e.chip_seen);
        assert_eq!(e.chip_lines, Some(117));
    }

    // Tabby's buffer endpoint drops spaces between glyphs unpredictably, which is why everything here matches on a
    // whitespace-stripped copy.
    #[test]
    fn reads_a_chip_whose_spaces_the_buffer_dropped() {
        assert_eq!(read_paste_evidence("[Pastedtext#2+45lines]", "x").chip_lines, Some(45));
    }

    #[test]
    fn reads_a_chip_with_no_paste_number_and_the_singular_1_line() {
        assert_eq!(read_paste_evidence("[Pasted text +9 lines]", "x").chip_lines, Some(9));
        assert_eq!(read_paste_evidence("[Pasted text #1 +1 line]", "x").chip_lines, Some(1));
    }

    #[test]
    fn notices_a_chip_it_cannot_get_a_count_out_of() {
        let e = read_paste_evidence("[Pasted text #1]", "x");
        assert!(e.chip_seen);
        assert_eq!(e.chip_lines, None);
    }

    #[test]
    fn finds_the_sentinel_across_dropped_whitespace() {
        assert!(read_paste_evidence("he llo fr om tab", "hellofrom").sentinel_seen);
    }

    #[test]
    fn reports_nothing_for_an_empty_buffer_and_never_sees_an_empty_sentinel() {
        assert!(!read_paste_evidence("", "hellofrom").sentinel_seen);
        assert!(!read_paste_evidence("anything at all", "").sentinel_seen);
    }

    #[test]
    fn confirms_an_echoed_paste_on_the_strength_of_its_visible_front() {
        let v = judge_paste(&PasteEvidence { sentinel_seen: true, chip_seen: false, chip_lines: None }, 0);
        assert!(v.landed && v.confirmed);
    }

    // The correction that cost a measurement to find: a 6,892-byte, 76-line payload delivered COMPLETELY into an idle
    // tab while its chip read "+10 lines". The chip's count does not track the payload, so a shortfall is not
    // evidence of truncation and must not fail the send.
    #[test]
    fn treats_a_collapsed_chip_as_landed_but_not_confirmed_whatever_it_counts() {
        for chip_lines in [Some(10), Some(60), Some(119), None] {
            let v = judge_paste(&PasteEvidence { sentinel_seen: false, chip_seen: true, chip_lines }, 120);
            assert!(v.landed);
            assert!(!v.confirmed);
        }
    }

    #[test]
    fn names_the_two_ways_to_actually_establish_completeness() {
        let v = judge_paste(&PasteEvidence { sentinel_seen: false, chip_seen: true, chip_lines: Some(10) }, 120);
        assert!(v.detail.contains("--verify"));
        assert!(v.detail.contains("--path"));
    }

    #[test]
    fn rejects_a_buffer_showing_no_sign_of_the_text_at_all() {
        let v = judge_paste(&PasteEvidence::default(), 40);
        assert!(!v.landed && !v.confirmed);
    }

    const PAYLOAD: &str = "FRONT-MARKER: alpha-7391\nfiller filler filler filler filler\nEND-MARKER: omega-5520 do the thing now";

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }
    fn head(n: usize) -> String {
        PAYLOAD.chars().take(n).collect()
    }
    fn tail(n: usize) -> String {
        let c: Vec<char> = PAYLOAD.chars().collect();
        c[c.len() - n..].iter().collect()
    }

    #[test]
    fn confirms_a_payload_whose_front_and_tail_both_reached_the_session() {
        // Claude appends its own context to the recorded message, so the received text is a superset — hence
        // containment rather than equality.
        let received = v(&[&format!("{PAYLOAD}\n<system-reminder>some appended context</system-reminder>")]);
        assert!(judge_delivery(PAYLOAD, Some(&received)).delivered);
    }

    // Whitespace differs on every hop: send converts LF to CR, the transcript stores LF, and the terminal may re-wrap.
    #[test]
    fn ignores_whitespace_differences_between_what_was_sent_and_what_was_stored() {
        assert!(judge_delivery(PAYLOAD, Some(&v(&[&PAYLOAD.replace('\n', "\r\n  ")]))).delivered);
    }

    // The race that produced a false failure: a `--path` handoff tells the tab to read a file, so the NEWEST user-role
    // entry becomes the file it read. The payload has to be found among all the messages, not just the last.
    #[test]
    fn finds_the_payload_even_when_later_messages_have_piled_on_top_of_it() {
        let received = v(&[
            "some earlier instruction",
            PAYLOAD,
            "BUG REPORT (test fixture)\nobservation 001: entirely unrelated file contents",
        ]);
        assert!(judge_delivery(PAYLOAD, Some(&received)).delivered);
    }

    #[test]
    fn identifies_a_front_clipped_delivery_as_such() {
        let r = judge_delivery(PAYLOAD, Some(&v(&[&tail(60)])));
        assert!(!r.delivered);
        assert!(r.detail.contains("END of the payload but not its FRONT"));
    }

    #[test]
    fn identifies_a_delivery_cut_short_at_the_end() {
        let r = judge_delivery(PAYLOAD, Some(&v(&[&head(60)])));
        assert!(!r.delivered);
        assert!(r.detail.contains("FRONT of the payload but not its end"));
    }

    // Both ends present but in DIFFERENT messages is not a delivery: the payload was never received whole.
    #[test]
    fn does_not_accept_the_two_ends_arriving_in_separate_messages() {
        assert!(!judge_delivery(PAYLOAD, Some(&v(&[&head(60), &tail(60)]))).delivered);
    }

    #[test]
    fn reports_unrelated_messages_as_matching_neither_end_and_says_how_many_it_saw() {
        let r = judge_delivery(PAYLOAD, Some(&v(&["something else", "and another thing"])));
        assert!(!r.delivered);
        assert!(r.detail.contains("none of the 2 message(s)"));
    }

    // "I could not check" must never read as "it arrived".
    #[test]
    fn reports_nothing_recorded_as_a_failed_verification_not_a_pass() {
        for empty in [None, Some(&[][..])] {
            let r = judge_delivery(PAYLOAD, empty);
            assert!(!r.delivered);
            assert!(r.detail.contains("has not recorded any message"));
        }
    }
}
