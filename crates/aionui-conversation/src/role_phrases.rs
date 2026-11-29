//! Quick phrases a role learns from how the user talks to it.
//!
//! The role's upkeep reads the short messages the user sent in the role's
//! thread, has the model group the different wordings of one recurring
//! request, and keeps each group as one phrase the input box offers, with
//! the wordings the user typed. How often each was sent is counted here from
//! the messages, never taken from the model.

use std::collections::{HashMap, HashSet};
use std::iter::once;
use std::sync::Arc;
use std::time::Duration;

use aionui_ai_agent::IWorkerTaskManager;
use aionui_ai_agent::title::{SUMMARY_TIMEOUT, TitleGenerator};
use aionui_api_types::{RolePhrase, RolePhrasesResponse};
use aionui_common::now_ms;
use serde::Deserialize;
use tracing::{info, warn};

use crate::role_retrospective::extract_json_object;
use crate::role_thread::{Line, RoleThreadMark, Speaker};
use crate::service::{ConversationRolePort, ConversationService};

/// Longest message (in characters) that can be one wording of a phrase.
const MESSAGE_MAX_CHARS: usize = 80;
/// Longest text a phrase sends.
const PHRASE_MAX_CHARS: usize = 40;
/// How many distinct messages the model reads, the most recently sent first.
const MAX_MESSAGES: usize = 300;
/// How many phrases a role keeps.
const MAX_PHRASES: usize = 12;
/// A request sent fewer times than this is not a habit yet.
const MIN_USES: u32 = 2;
/// Fewest letters (punctuation and spacing aside) a phrase needs: anything
/// shorter is a reply ("可以", "你看看"), not a request.
const MIN_PHRASE_CHARS: usize = 4;
/// Words that, with one letter or digit after them, pick among options the role offered.
const OPTION_PICKS: [&str; 4] = ["方案", "选项", "option", "plan"];
const HOUR_MS: i64 = 60 * 60 * 1_000;
/// A send counts half as much for every fortnight it is older.
const HEAT_HALF_LIFE_MS: i64 = 14 * 24 * HOUR_MS;
/// A request not made for this long is no longer kept as a phrase.
const FADE_AFTER_MS: i64 = 30 * 24 * HOUR_MS;
/// The user had sent the thread nothing for this long: the next message opens a talk.
const OPENING_GAP_MS: i64 = 3 * HOUR_MS;
/// New short messages since the last draw that bring the next one forward.
const EARLY_SENDS: usize = 5;
/// How long the user is quiet before an early draw.
const EARLY_QUIET_MS: i64 = 10 * 60 * 1_000;
/// Draws stay at least this far apart, early or not.
const EARLY_GAP_MS: i64 = HOUR_MS;
const END_MARKER: &str = "[end]";
/// Wrappers the input box adds around what the user typed.
const RELAYED_MARKER: &str = "[[AION_SESSION_MESSAGE]]";
const QUOTE_CLOSE: &str = "[[/YI_COMPANION_QUOTE]]";
const WRAPPER_OPEN: &str = "[[";

const PHRASES_INSTRUCTIONS: &str = "\
You are tidying the quick phrases of a resident assistant role: short messages the user sends the role again and again, \
offered above the input box so the user can send one with a click.

Below are the short messages the user has sent this role, numbered, each with how many times it was sent. Group the \
messages that make the same request in different words, and give each group the one phrase it sends.

Rules:
1. A group is one recurring request the user is likely to make again: a check, a status question, a standing instruction. \
Leave out acknowledgements and one-word replies (\"ok\", \"可以\", \"继续\"), answers to something the role asked, and \
one-off requests tied to a single moment.
2. Only messages that ask for the same thing belong together. A phrase must make sense sent on its own, with nothing before it.
3. Write each phrase as the user would type it, in the user's language, at most about 30 characters. Prefer the user's own \
most used wording, made general: drop one-off details such as a single date, file, or count.
4. When an existing phrase covers the same request, give its id and keep its text unless the user's wording clearly changed.
5. Leave out groups whose messages were sent fewer than 2 times in total.
6. Output a single JSON object (no markdown commentary) followed on its own final line by `[end]`:
{\"phrases\": [{\"id\": \"(only for an existing phrase)\", \"text\": \"...\", \"members\": [1, 4, 7]}]}
[end]";

/// One distinct message the user sent: its newest wording, how often, and when last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SentMessage {
    pub text: String,
    pub count: u32,
    pub last_at: i64,
    /// When each send went out, oldest first.
    pub sends: Vec<i64>,
    /// How many of the sends opened a talk (see [`OPENING_GAP_MS`]).
    pub openers: u32,
}

/// The words the user typed in a stored message, without the files it
/// carried or the reply it quoted. `None` for a message relayed from another
/// session, and for one too long or spread over lines to be sent again as is.
fn typed_words(content: &str) -> Option<&str> {
    if content.contains(RELAYED_MARKER) {
        return None;
    }
    let mut text = content;
    // The user's words follow the quote block, whose quoted text may itself hold the closing tag.
    if let Some(end) = text.rfind(QUOTE_CLOSE) {
        text = &text[end + QUOTE_CLOSE.len()..];
    }
    // Attachments, mentioned sessions and roles are appended after the words.
    if let Some(start) = text.find(WRAPPER_OPEN) {
        text = &text[..start];
    }
    let text = text.trim();
    (!text.is_empty() && !text.contains('\n') && text.chars().count() <= MESSAGE_MAX_CHARS).then_some(text)
}

/// The key two wordings share when they are the same message: spacing
/// collapsed, closing punctuation dropped, lower case. Matches the input
/// box's own matching of what the user types.
fn normalize(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .trim_end_matches(|c: char| c.is_whitespace() || "。．.!！?？~～…".contains(c))
        .to_lowercase()
}

/// The user's messages in `lines` (oldest first) that could be sent again as
/// is, one per wording, the most recently sent first and at most
/// [`MAX_MESSAGES`]. Every message the user wrote, long ones too, counts
/// toward telling whether the next one opened a talk.
fn sent_messages(lines: &[Line]) -> Vec<SentMessage> {
    let mut index_of: HashMap<String, usize> = HashMap::new();
    let mut messages: Vec<SentMessage> = Vec::new();
    let mut previous_at: Option<i64> = None;
    for line in lines.iter().filter(|line| line.speaker == Speaker::User) {
        if line.text.contains(RELAYED_MARKER) {
            continue;
        }
        let at = line.mark.created_at;
        let opener = previous_at.is_none_or(|previous| at.saturating_sub(previous) >= OPENING_GAP_MS);
        previous_at = Some(at);
        let Some(words) = typed_words(&line.text) else {
            continue;
        };
        let key = normalize(words);
        if key.is_empty() {
            continue;
        }
        let index = *index_of.entry(key).or_insert_with(|| {
            messages.push(SentMessage {
                text: words.to_owned(),
                count: 0,
                last_at: at,
                sends: Vec::new(),
                openers: 0,
            });
            messages.len() - 1
        });
        let message = &mut messages[index];
        message.count += 1;
        message.sends.push(at);
        message.openers += u32::from(opener);
        if at >= message.last_at {
            message.last_at = at;
            words.clone_into(&mut message.text);
        }
    }
    messages.sort_by(|a, b| b.last_at.cmp(&a.last_at));
    messages.truncate(MAX_MESSAGES);
    messages
}

/// Whether `text` can be a phrase: long enough to be a request, and not a
/// pick among options the role offered (`方案 a`, `option 2`).
fn learnable(text: &str) -> bool {
    let core: String = text
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    core.chars().count() >= MIN_PHRASE_CHARS
        && !OPTION_PICKS
            .iter()
            .any(|pick| core.strip_prefix(pick).is_some_and(|rest| rest.chars().count() == 1))
}

/// How much a send `age_ms` old still weighs (see [`HEAT_HALF_LIFE_MS`]).
fn decay(age_ms: i64) -> f64 {
    0.5_f64.powf(age_ms.max(0) as f64 / HEAT_HALF_LIFE_MS as f64)
}

/// What `sends` weigh together at `at`, to three decimals.
fn heat_at(sends: &[i64], at: i64) -> f64 {
    let heat: f64 = sends.iter().map(|&sent| decay(at.saturating_sub(sent))).sum();
    (heat * 1_000.0).round() / 1_000.0
}

/// Whether a draw is worth making before the daily pass: the user has sent
/// [`EARLY_SENDS`] short messages the last draw did not count, has been quiet
/// for [`EARLY_QUIET_MS`], and the last draw (`updated_at`) is an hour old.
fn phrases_due_early(updated_at: i64, now: i64, quiet_for: i64, new_sends: usize) -> bool {
    new_sends >= EARLY_SENDS && quiet_for >= EARLY_QUIET_MS && now.saturating_sub(updated_at) >= EARLY_GAP_MS
}

/// Whether the phrases need drawing again from the thread `thread_id`: the
/// user sent something there since they were last drawn (`through_at` is the
/// newest send now), and there are at least [`MIN_USES`] sends to group.
fn phrases_due(existing: &RolePhrasesResponse, thread_id: &str, through_at: i64, messages: &[SentMessage]) -> bool {
    let sends: u32 = messages.iter().map(|message| message.count).sum();
    if sends < MIN_USES {
        return false;
    }
    existing.conversation_id != thread_id || through_at > existing.through_at
}

/// The model's whole prompt: its rules, the phrases the role has, and the
/// numbered messages to group.
fn phrases_prompt(existing: &[RolePhrase], messages: &[SentMessage]) -> String {
    let mut prompt = String::from(PHRASES_INSTRUCTIONS);
    prompt.push_str("\n\n<existing-phrases>\n");
    if existing.is_empty() {
        prompt.push_str("(none)\n");
    }
    for phrase in existing {
        prompt.push_str(&format!(
            "{} | {} | {}\n",
            phrase.id,
            phrase.text,
            phrase.variants.join(" / ")
        ));
    }
    prompt.push_str("</existing-phrases>\n\n<messages>\n");
    for (index, message) in messages.iter().enumerate() {
        prompt.push_str(&format!("[{}] ×{} {}\n", index + 1, message.count, message.text));
    }
    prompt.push_str("</messages>");
    prompt
}

#[derive(Debug, Default, Deserialize)]
struct ParsedPhrases {
    #[serde(default)]
    phrases: Vec<ParsedPhrase>,
}

/// One group as the model wrote it: the existing phrase it continues, what
/// it sends, and the 1-based numbers of the messages in it.
#[derive(Debug, Default, Deserialize)]
struct ParsedPhrase {
    #[serde(default)]
    id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    members: Vec<usize>,
}

fn parse_phrases_output(raw: &str) -> Option<Vec<ParsedPhrase>> {
    let stripped = crate::strip_think_tags(raw);
    let trimmed = stripped.trim_end();
    let body = trimmed.strip_suffix(END_MARKER).unwrap_or(trimmed).trim();
    let parsed: ParsedPhrases = serde_json::from_str(extract_json_object(body)?).ok()?;
    Some(parsed.phrases)
}

/// The id of the existing phrase a group continues: the one the model named,
/// else the one sharing the most wordings with it; `None` when it is new.
fn continued_id(
    named: &str,
    text: &str,
    variants: &[String],
    existing: &[RolePhrase],
    taken: &HashSet<String>,
) -> Option<String> {
    let free = |phrase: &&RolePhrase| !taken.contains(&phrase.id);
    if let Some(phrase) = existing.iter().filter(free).find(|phrase| phrase.id == named.trim()) {
        return Some(phrase.id.clone());
    }
    let keys: HashSet<String> = variants
        .iter()
        .map(|v| normalize(v))
        .chain(once(normalize(text)))
        .collect();
    existing
        .iter()
        .filter(free)
        .map(|phrase| {
            let shared = phrase
                .variants
                .iter()
                .chain(once(&phrase.text))
                .filter(|wording| keys.contains(&normalize(wording)))
                .count();
            (phrase, shared)
        })
        .filter(|(_, shared)| *shared > 0)
        .max_by_key(|(_, shared)| *shared)
        .map(|(phrase, _)| phrase.id.clone())
}

/// The phrases the model's `groups` make of `messages`. A group's count,
/// weight and wordings come from the messages it names, each message counting
/// toward one group only. A group is dropped when sent fewer than
/// [`MIN_USES`] times, not sent for [`FADE_AFTER_MS`], or when its text is
/// empty, longer than a phrase, or too slight to be one (see [`learnable`]).
/// The ones weighing most now come first.
fn assemble_phrases(
    groups: Vec<ParsedPhrase>,
    messages: &[SentMessage],
    existing: &[RolePhrase],
    now: i64,
) -> Vec<RolePhrase> {
    let mut claimed = vec![false; messages.len()];
    let mut taken: HashSet<String> = HashSet::new();
    let mut phrases = Vec::new();
    for (position, group) in groups.into_iter().enumerate() {
        let text = group.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.chars().count() > PHRASE_MAX_CHARS || !learnable(&text) {
            continue;
        }
        let mut members: Vec<&SentMessage> = Vec::new();
        for number in group.members {
            let Some(index) = number.checked_sub(1).filter(|index| *index < messages.len()) else {
                continue;
            };
            if !claimed[index] {
                claimed[index] = true;
                members.push(&messages[index]);
            }
        }
        let count: u32 = members.iter().map(|message| message.count).sum();
        let last_at = members.iter().map(|message| message.last_at).max().unwrap_or(0);
        if count < MIN_USES || now.saturating_sub(last_at) > FADE_AFTER_MS {
            continue;
        }
        members.sort_by(|a, b| b.count.cmp(&a.count).then(b.last_at.cmp(&a.last_at)));
        let variants: Vec<String> = members.iter().map(|message| message.text.clone()).collect();
        let sends: Vec<i64> = members
            .iter()
            .flat_map(|message| message.sends.iter().copied())
            .collect();
        let id = continued_id(&group.id, &text, &variants, existing, &taken)
            .unwrap_or_else(|| format!("ph-{now:x}-{position}"));
        taken.insert(id.clone());
        phrases.push(RolePhrase {
            id,
            text,
            variants,
            count,
            last_at,
            heat: heat_at(&sends, last_at),
            openers: members.iter().map(|message| message.openers).sum(),
        });
    }
    let weight_now = |phrase: &RolePhrase| phrase.heat * decay(now.saturating_sub(phrase.last_at));
    phrases.sort_by(|a, b| {
        weight_now(b)
            .total_cmp(&weight_now(a))
            .then(b.count.cmp(&a.count))
            .then(b.last_at.cmp(&a.last_at))
    });
    phrases.truncate(MAX_PHRASES);
    phrases
}

impl ConversationService {
    /// Draw the role's quick phrases again from its thread `thread_id` when
    /// the user sent something there since the last time. `Ok(true)` when they
    /// were drawn again, `Err` with a short reason when the engine could not
    /// group them or they could not be kept.
    pub(crate) async fn refresh_role_phrases(
        &self,
        port: &Arc<dyn ConversationRolePort>,
        user_id: &str,
        assistant_id: &str,
        thread_id: &str,
        generator: &dyn TitleGenerator,
    ) -> Result<bool, String> {
        let existing = port.role_phrases(assistant_id).await.unwrap_or_default();
        let lines = self
            .thread_lines(user_id, thread_id, None)
            .await
            .map_err(|error| format!("phrases: {error}"))?;
        let messages = sent_messages(&lines);
        let through_at = messages.iter().map(|message| message.last_at).max().unwrap_or(0);
        if !phrases_due(&existing, thread_id, through_at, &messages) {
            return Ok(false);
        }

        let prompt = phrases_prompt(&existing.phrases, &messages);
        let answer =
            match tokio::time::timeout(SUMMARY_TIMEOUT + Duration::from_secs(30), generator.summarize(&prompt)).await {
                Ok(Ok(answer)) => answer,
                Ok(Err(error)) => {
                    warn!(assistant_id, error = %error, "role phrases: summarize failed");
                    return Err(format!("phrases: {error}"));
                }
                Err(_) => {
                    warn!(assistant_id, "role phrases: summarize timed out");
                    return Err("phrases: timed out".to_owned());
                }
            };
        let Some(groups) = parse_phrases_output(&answer) else {
            warn!(assistant_id, "role phrases: model answer was not valid JSON");
            return Err("phrases: the answer was not valid JSON".to_owned());
        };

        let now = now_ms();
        let phrases = assemble_phrases(groups, &messages, &existing.phrases, now);
        let kept = phrases.len();
        let book = RolePhrasesResponse {
            phrases,
            updated_at: now,
            conversation_id: thread_id.to_owned(),
            through_at,
        };
        if !port.save_role_phrases(assistant_id, &book).await {
            return Err("phrases: not saved".to_owned());
        }
        info!(
            assistant_id,
            messages = messages.len(),
            phrases = kept,
            "role phrases drawn again"
        );
        Ok(true)
    }

    /// Draw the role's quick phrases ahead of its daily pass once they are
    /// due early (see [`phrases_due_early`]), `quiet_for` being how long the
    /// user has sent nothing anywhere. Only a thread whose runtime is up is
    /// drawn, on its isolated summarizer: nothing is woken for it. `Ok(true)`
    /// when the phrases were drawn again.
    pub async fn draw_role_phrases_early(
        &self,
        user_id: &str,
        assistant_id: &str,
        thread_id: &str,
        quiet_for: i64,
        task_manager: &Arc<dyn IWorkerTaskManager>,
    ) -> Result<bool, String> {
        let Some(port) = self.role_port() else {
            return Ok(false);
        };
        let now = now_ms();
        if quiet_for < EARLY_QUIET_MS {
            return Ok(false);
        }
        let existing = port.role_phrases(assistant_id).await.unwrap_or_default();
        if now.saturating_sub(existing.updated_at) < EARLY_GAP_MS {
            return Ok(false);
        }
        // Only what came after the last draw needs reading to count what it missed.
        let counted_through =
            (existing.conversation_id == thread_id && existing.through_at > 0).then(|| RoleThreadMark {
                created_at: existing.through_at,
                id: String::new(),
            });
        let lines = self
            .thread_lines(user_id, thread_id, counted_through.as_ref())
            .await
            .map_err(|error| format!("phrases: {error}"))?;
        let since = counted_through.as_ref().map_or(i64::MIN, |mark| mark.created_at);
        let new_sends = lines
            .iter()
            .filter(|line| line.speaker == Speaker::User && line.mark.created_at > since)
            .filter(|line| typed_words(&line.text).is_some())
            .count();
        if !phrases_due_early(existing.updated_at, now, quiet_for, new_sends) {
            return Ok(false);
        }
        let Some(live) = task_manager.get_task(thread_id) else {
            return Ok(false);
        };
        let Some(generator) = live.summarizer().await else {
            return Ok(false);
        };
        let _pass = crate::lock_role_pass(assistant_id).await;
        self.refresh_role_phrases(&port, user_id, assistant_id, thread_id, generator.as_ref())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::role_thread::RoleThreadMark;

    fn line(speaker: Speaker, at: i64, text: &str) -> Line {
        Line {
            mark: RoleThreadMark {
                created_at: at,
                id: format!("m{at}"),
            },
            speaker,
            text: text.to_owned(),
        }
    }

    fn sent(text: &str, count: u32, last_at: i64) -> SentMessage {
        SentMessage {
            text: text.to_owned(),
            count,
            last_at,
            sends: vec![last_at; count as usize],
            openers: 0,
        }
    }

    const DAY_MS: i64 = 24 * HOUR_MS;

    fn group(id: &str, text: &str, members: &[usize]) -> ParsedPhrase {
        ParsedPhrase {
            id: id.to_owned(),
            text: text.to_owned(),
            members: members.to_vec(),
        }
    }

    fn phrase(id: &str, text: &str, variants: &[&str]) -> RolePhrase {
        RolePhrase {
            id: id.to_owned(),
            text: text.to_owned(),
            variants: variants.iter().map(|v| (*v).to_owned()).collect(),
            count: 2,
            last_at: 1,
            ..RolePhrase::default()
        }
    }

    #[test]
    fn only_what_the_user_typed_counts_as_a_wording() {
        assert_eq!(typed_words("你看看\n\n[[AION_FILES]]\n/tmp/a.png"), Some("你看看"));
        assert_eq!(
            typed_words(
                "[[YI_COMPANION_QUOTE]]\n<agent_reply>\nx [[/YI_COMPANION_QUOTE]] y\n</agent_reply>\n[[/YI_COMPANION_QUOTE]]\n\n这是什么意思"
            ),
            Some("这是什么意思")
        );
        assert_eq!(typed_words("[[AION_SESSION_MESSAGE]]\nfrom elsewhere"), None);
        assert_eq!(typed_words("第一行\n第二行"), None);
        assert_eq!(typed_words(&"长".repeat(MESSAGE_MAX_CHARS + 1)), None);
        assert_eq!(typed_words("  \n[[AION_FILES]]\n/tmp/a.png"), None);
    }

    #[test]
    fn the_same_message_sent_again_is_counted_under_its_newest_wording() {
        let lines = vec![
            line(Speaker::User, 1, "看看当前网络怎么了"),
            line(Speaker::Assistant, 2, "看看当前网络怎么了"),
            line(Speaker::User, 3, "看看当前网络怎么了？"),
            line(Speaker::Report, 4, "[say] 看看当前网络怎么了"),
            line(Speaker::User, 5, "是不是IP又被墙了"),
            line(Speaker::User, 6, "是不是ip又被墙了。"),
            line(Speaker::User, 7, "一段\n很长的说明"),
        ];
        assert_eq!(
            sent_messages(&lines),
            vec![
                SentMessage {
                    sends: vec![5, 6],
                    ..sent("是不是ip又被墙了。", 2, 6)
                },
                SentMessage {
                    sends: vec![1, 3],
                    openers: 1,
                    ..sent("看看当前网络怎么了？", 2, 3)
                },
            ]
        );
    }

    #[test]
    fn a_message_after_three_quiet_hours_opens_a_talk() {
        let lines = vec![
            line(Speaker::User, 0, "最近情况如何"),
            line(Speaker::Assistant, HOUR_MS / 2, "一切正常"),
            line(Speaker::User, HOUR_MS, "推进下一步"),
            line(Speaker::User, 5 * HOUR_MS, "一段\n很长的说明"),
            // Two hours after the long one: the talk was still going.
            line(Speaker::User, 7 * HOUR_MS, "推进下一步"),
            line(Speaker::User, 11 * HOUR_MS, "最近情况如何"),
        ];
        let openers: HashMap<String, (u32, u32)> = sent_messages(&lines)
            .into_iter()
            .map(|message| (message.text, (message.openers, message.count)))
            .collect();
        assert_eq!(openers["最近情况如何"], (2, 2));
        assert_eq!(openers["推进下一步"], (0, 2));
    }

    #[test]
    fn replies_and_picks_among_options_are_not_phrases() {
        for slight in ["你看看", "可以。", "方案 a", "Option 2", "选项三", "b"] {
            assert!(!learnable(slight), "{slight}");
        }
        for request in ["看看日志", "推进下一步", "是否有真实访客", "plan the next step"] {
            assert!(learnable(request), "{request}");
        }
    }

    #[test]
    fn this_fortnight_weighs_more_and_a_month_unused_fades() {
        let now = 100 * DAY_MS;
        let messages = vec![
            sent("看看中继节点情况", 4, now - 28 * DAY_MS),
            sent("家宽 ip 变了吗", 2, now - HOUR_MS),
            sent("看看旧服务器状态", 9, now - 31 * DAY_MS),
        ];
        let groups = vec![
            group("", "看看中继节点情况", &[1]),
            group("", "家宽 IP 变了吗", &[2]),
            group("", "看看旧服务器状态", &[3]),
        ];
        let phrases = assemble_phrases(groups, &messages, &[], now);
        let texts: Vec<&str> = phrases.iter().map(|p| p.text.as_str()).collect();
        // Four sends four weeks back weigh one now; two this hour weigh two.
        assert_eq!(texts, vec!["家宽 IP 变了吗", "看看中继节点情况"]);
        assert_eq!(phrases[1].heat, 4.0);
        assert_eq!(phrases[1].count, 4);
    }

    #[test]
    fn a_draw_comes_early_after_five_new_messages_and_ten_quiet_minutes() {
        let now = 10 * DAY_MS;
        let quiet = EARLY_QUIET_MS;
        assert!(phrases_due_early(0, now, quiet, 5));
        assert!(!phrases_due_early(0, now, quiet, 4));
        assert!(!phrases_due_early(0, now, quiet - 1, 5));
        assert!(!phrases_due_early(now - HOUR_MS + 1, now, quiet, 9));
        assert!(phrases_due_early(now - HOUR_MS, now, quiet, 9));
    }

    #[test]
    fn phrases_are_drawn_again_only_after_something_new_was_sent() {
        let messages = vec![sent("看看网络", 2, 50)];
        let drawn = RolePhrasesResponse {
            conversation_id: "t1".to_owned(),
            through_at: 50,
            ..Default::default()
        };
        assert!(!phrases_due(&drawn, "t1", 50, &messages));
        assert!(phrases_due(&drawn, "t1", 60, &messages));
        assert!(phrases_due(&drawn, "t2", 50, &messages));
        assert!(phrases_due(&RolePhrasesResponse::default(), "t1", 50, &messages));
        assert!(!phrases_due(
            &RolePhrasesResponse::default(),
            "t1",
            50,
            &[sent("看看网络", 1, 50)]
        ));
    }

    #[test]
    fn counts_and_wordings_come_from_the_messages_not_the_model() {
        let messages = vec![
            sent("看看两个claude-pro最近的网络情况", 1, 90),
            sent("看看当前网络怎么了", 3, 80),
            sent("可以", 5, 70),
            sent("是不是ip又被墙了", 1, 60),
            sent("推进下一步", 1, 50),
        ];
        let groups = vec![
            // Bad and repeated numbers are ignored.
            group("", "看看两个 claude-pro 沙箱最近的网络情况", &[1, 2, 2, 0, 99]),
            // A message already in a group does not count again.
            group("", "看看网络", &[2, 4]),
            // Sent once: not a habit yet.
            group("", "推进下一步", &[5]),
            group("", &"长".repeat(PHRASE_MAX_CHARS + 1), &[3]),
        ];
        let phrases = assemble_phrases(groups, &messages, &[], 0x10);
        assert_eq!(phrases.len(), 1);
        let network = &phrases[0];
        assert_eq!(network.text, "看看两个 claude-pro 沙箱最近的网络情况");
        assert_eq!(network.count, 4);
        assert_eq!(network.last_at, 90);
        assert_eq!(
            network.variants,
            vec!["看看当前网络怎么了", "看看两个claude-pro最近的网络情况"]
        );
        assert_eq!(network.id, "ph-10-0");
    }

    #[test]
    fn a_phrase_keeps_its_id_while_the_request_stays_the_same() {
        let messages = vec![
            sent("是否有真实访客", 3, 30),
            sent("看看最新的seo数据", 2, 20),
            sent("最近进度如何", 2, 10),
        ];
        let existing = vec![
            phrase("ph-a", "看看最近是否有真实访客", &["是否有真实访客"]),
            phrase("ph-b", "看看最新的 SEO 数据", &["看看最新的SEO数据"]),
        ];
        let groups = vec![
            // Named by the model.
            group("ph-a", "看看最近是否有真实访客", &[1]),
            // Not named, but shares a wording (case aside).
            group("", "看看最新的 SEO 数据情况", &[2]),
            // A name already taken is not reused.
            group("ph-a", "最近项目进度如何", &[3]),
        ];
        let phrases = assemble_phrases(groups, &messages, &existing, 0xff);
        let ids: Vec<&str> = phrases.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["ph-a", "ph-b", "ph-ff-2"]);
    }

    #[test]
    fn at_most_a_dozen_phrases_are_kept_most_used_first() {
        let messages: Vec<SentMessage> = (0..20).map(|i| sent(&format!("看看请求{i}"), 2 + i, 100)).collect();
        let groups: Vec<ParsedPhrase> = (0..20).map(|i| group("", &format!("看看请求{i}"), &[i + 1])).collect();
        let phrases = assemble_phrases(groups, &messages, &[], 1);
        assert_eq!(phrases.len(), MAX_PHRASES);
        assert_eq!(phrases[0].text, "看看请求19");
        assert!(phrases.windows(2).all(|pair| pair[0].count >= pair[1].count));
    }

    #[test]
    fn the_answer_is_read_past_fences_and_think_tags() {
        let raw = "<think>grouping</think>```json\n{\"phrases\": [{\"text\": \"看看网络\", \"members\": [1, 2]}]}\n```\n[end]";
        let groups = parse_phrases_output(raw).expect("parsed");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].members, vec![1, 2]);
        assert!(groups[0].id.is_empty());
        assert!(parse_phrases_output("no json here").is_none());
    }

    #[test]
    fn the_prompt_numbers_the_messages_and_lists_the_phrases_kept() {
        let prompt = phrases_prompt(
            &[phrase("ph-a", "看看网络", &["看看当前网络怎么了", "网络好吗"])],
            &[sent("看看当前网络怎么了", 3, 1), sent("网络好吗", 1, 1)],
        );
        assert!(prompt.contains("ph-a | 看看网络 | 看看当前网络怎么了 / 网络好吗"));
        assert!(prompt.contains("[1] ×3 看看当前网络怎么了\n[2] ×1 网络好吗"));
        assert!(phrases_prompt(&[], &[]).contains("<existing-phrases>\n(none)\n"));
    }
}
