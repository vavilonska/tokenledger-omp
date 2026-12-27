use serde_json::{json, Value};

use super::JournalActivity;

const START: i64 = 1_783_864_800_000;

fn prompt(id: &str, parent: Option<&str>, role: &str, offset: i64) -> Value {
    json!({"type":"message", "id":id, "parentId":parent, "timestamp":START+offset,
        "message":{"role":role, "provider":"openai-codex"}})
}

fn answer(id: &str, parent: &str, offset: i64) -> Value {
    json!({"type":"message", "id":id, "parentId":parent, "timestamp":START+offset,
        "message":{"role":"assistant", "provider":"openai-codex", "stopReason":"stop",
            "usage":{"input":7}}})
}

fn finish(activity: JournalActivity) -> (bool, Vec<(i64, i64)>) {
    let mut spans = Vec::new();
    let complete = activity.finish(&mut spans);
    spans.sort_unstable();
    (complete, spans)
}

#[test]
fn transparent_ancestors_preserve_the_original_link_across_a_stream() {
    let mut activity = JournalActivity::default();
    activity.observe(&prompt("question", None, "user", 0));
    let key = activity.pending_link(Some("session")).unwrap().2;
    let mut parent = "question";
    for kind in [
        "custom",
        "compaction",
        "label",
        "model_change",
        "thinking_level_change",
        "service_tier_change",
    ] {
        activity.observe(&json!({"type":kind, "id":kind, "parentId":parent,
            "provider":"openai-codex"}));
        parent = kind;
    }
    let mut stream = answer("snapshot", parent, 4);
    stream["message"]["stopReason"] = json!("streaming");
    assert!(activity.observe(&stream).is_none());
    activity.observe(&json!({"type":"custom", "id":"tail", "parentId":"snapshot"}));
    let (end, start) = activity.observe(&answer("done", "tail", 7)).unwrap();
    assert_eq!((start, end.timestamp_millis()), (Some(START), START + 7));
    assert_eq!(activity.take_closed_link(Some("session")), Some(key));
    assert_eq!(finish(activity), (true, vec![]));
}

#[test]
fn one_answer_covers_the_whole_batch_but_not_its_sibling() {
    for role in ["toolResult", "user"] {
        let mut activity = JournalActivity::default();
        activity.observe(&prompt("first", None, role, 0));
        activity.observe(&json!({"type":"label", "id":"label", "parentId":"first"}));
        activity.observe(&prompt("second", Some("label"), role, 1));
        activity.observe(&prompt("sibling", Some("label"), role, 2));
        activity.observe(&prompt("third", Some("second"), role, 3));
        let reply = activity.observe(&answer("done", "third", 4)).unwrap();
        assert_eq!(reply.1, Some(START));
        assert!(activity.take_closed_link(Some("session")).is_none());
        assert_eq!(finish(activity), (true, vec![(START + 2, i64::MAX)]));
    }
}

#[test]
fn a_queued_prompt_cannot_absorb_a_stream_or_a_different_request() {
    for streaming in [false, true] {
        let mut activity = JournalActivity::default();
        let mut first = prompt("first", None, "user", 0);
        let parent = if streaming {
            activity.observe(&first);
            let mut stream = answer("stream", "first", 1);
            stream["message"]["stopReason"] = json!("in_progress");
            activity.observe(&stream);
            "stream"
        } else {
            first["requestId"] = json!("one");
            activity.observe(&first);
            "first"
        };
        let mut second = prompt("second", Some(parent), "user", 2);
        second["requestId"] = json!("two");
        activity.observe(&second);
        let reply = activity.observe(&answer("done", "second", 3)).unwrap();
        assert_eq!(reply.1, Some(START + 2));
        assert_eq!(finish(activity), (true, vec![(START, i64::MAX)]));
    }
}

#[test]
fn model_selection_is_local_to_the_parent_branch() {
    let mut activity = JournalActivity::default();
    for (id, provider) in [("ours", "openai-codex"), ("other", "anthropic")] {
        activity.observe(&json!({"type":"model_change", "id":id, "provider":provider}));
    }
    for (id, parent) in [("u", "ours"), ("foreign", "other")] {
        activity.observe(&json!({"type":"message", "id":id, "parentId":parent,
            "timestamp":START, "message":{"role":"user"}}));
    }
    let mut foreign = answer("other-reply", "foreign", 2);
    foreign["message"]["provider"] = json!("anthropic");
    activity.observe(&foreign);
    let key = activity.pending_link(Some("session")).unwrap().2;
    assert_eq!(
        activity.observe(&answer("done", "u", 4)).unwrap().1,
        Some(START)
    );
    assert_eq!(activity.take_closed_link(Some("session")), Some(key));
    assert_eq!(finish(activity), (true, vec![]));
}

#[test]
fn a_terminal_unmetered_reply_is_finite_activity_not_a_repair_or_silence() {
    for reason in ["aborted", "error", "stop"] {
        let mut activity = JournalActivity::default();
        activity.observe(&prompt("u", None, "user", 0));
        let mut reply = answer("reply", "u", 4);
        reply["message"]["stopReason"] = json!(reason);
        reply["message"].as_object_mut().unwrap().remove("usage");
        assert!(activity.observe(&reply).is_none());
        assert!(activity.take_closed_link(Some("session")).is_none());
        assert_eq!(finish(activity), (true, vec![(START, START + 4)]));
    }
}

#[test]
fn missing_usage_without_a_terminal_reason_stays_unresolved() {
    let mut activity = JournalActivity::default();
    activity.observe(&prompt("u", None, "user", 0));
    let row = json!({"type":"message", "id":"reply", "parentId":"u", "timestamp":START+4,
        "message":{"role":"assistant", "provider":"openai-codex"}});
    assert!(activity.observe(&row).is_none());
    assert_eq!(finish(activity), (false, vec![(START, i64::MAX)]));
}

#[test]
fn duplicate_metadata_or_contradictory_evidence_cannot_close_a_request() {
    for case in ["duplicate", "clock", "request", "foreign"] {
        let mut activity = JournalActivity::default();
        let mut user = prompt("u", None, "user", 0);
        user["requestId"] = json!("original");
        activity.observe(&user);
        activity.observe(&json!({"type":"custom", "id":"alias", "parentId":"u"}));
        let mut reply = answer("reply", "alias", 4);
        match case {
            "duplicate" => {
                activity.observe(&json!({"type":"label", "id":"alias", "parentId":"other"}));
            }
            "clock" => reply["message"]["timestamp"] = json!(START - 1),
            "request" => reply["requestId"] = json!("different"),
            "foreign" => reply["message"]["provider"] = json!("anthropic"),
            _ => unreachable!(),
        }
        activity.observe(&reply);
        assert!(activity.take_closed_link(Some("session")).is_none());
        assert_eq!(finish(activity), (false, vec![(START, i64::MAX)]), "{case}");
    }
}

#[test]
fn an_early_reply_requires_ordered_omp_user_clocks_and_a_unique_metered_branch() {
    for case in [
        "pi",
        "early",
        "reversed",
        "tool",
        "legacy",
        "unmetered",
        "stream",
    ] {
        let mut journal = if case == "pi" {
            JournalActivity::default()
        } else {
            JournalActivity::omp()
        };
        let role = if case == "tool" { "toolResult" } else { "user" };
        let mut user = prompt("u", None, role, 10);
        user["message"]["timestamp"] = json!(START + if case == "reversed" { 11 } else { 3 });
        journal.observe(&user);
        let mut reply = answer("reply", "u", 20);
        reply["message"]["timestamp"] = json!(START + if case == "early" { 2 } else { 7 });
        match case {
            "legacy" => reply["parentId"] = serde_json::Value::Null,
            "unmetered" => reply["message"]["usage"] = serde_json::Value::Null,
            "stream" => reply["message"]["stopReason"] = json!("streaming"),
            _ => {}
        }
        journal.observe(&reply);
        assert!(journal.take_closed_link(Some("session")).is_none());
        let (complete, spans) = finish(journal);
        assert!(!complete, "{case}");
        assert!(spans.contains(&(START + 10, i64::MAX)), "{case}");
    }
}

#[test]
fn a_shared_ancestor_does_not_disambiguate_two_response_streams() {
    for identified in [false, true] {
        let mut activity = JournalActivity::default();
        activity.observe(&prompt("u", None, "user", 0));
        for (id, offset) in [("a", 1), ("b", 2)] {
            let mut stream = answer(id, "u", offset);
            stream["message"]["stopReason"] = json!("streaming");
            stream["message"]["responseId"] = json!(id);
            activity.observe(&stream);
        }
        activity.observe(&json!({"type":"label", "id":"alias", "parentId":"u"}));
        let mut reply = answer("done", "alias", 3);
        if identified {
            reply["message"]["responseId"] = json!("b");
        }
        let span = activity.observe(&reply).unwrap();
        assert!(activity.take_closed_link(Some("session")).is_none());
        if identified {
            assert_eq!(span.1, Some(START + 2));
            assert_eq!(finish(activity), (true, vec![(START, i64::MAX)]));
        } else {
            assert_eq!(span.1, None);
            assert_eq!(
                finish(activity),
                (false, vec![(START, i64::MAX), (START + 2, i64::MAX)])
            );
        }
    }
}

#[test]
fn extension_rows_and_side_usage_keep_the_main_request_on_its_branch() {
    let mut activity = JournalActivity::default();
    activity.observe(&prompt("u", None, "user", 0));
    let key = activity.pending_link(Some("session")).unwrap().2;
    activity.observe(&json!({"type":"custom_message", "id":"note", "parentId":"u"}));
    activity.observe(&json!({"type":"mode_change", "id":"mode", "parentId":"note"}));
    let side = json!({"type":"model_usage", "id":"title", "parentId":"mode",
        "purpose":"title", "provider":"openai-codex", "timestamp":START+2, "usage":{"input":3}});
    assert_eq!(activity.observe(&side).unwrap().1, None);
    assert!(activity.take_closed_link(Some("session")).is_none());
    activity.observe(&json!({"type":"title_change", "id":"rename", "parentId":"title"}));
    activity.observe(&json!({"type":"message", "id":"dev", "parentId":"rename",
        "message":{"role":"developer"}}));
    let reply = activity.observe(&answer("done", "dev", 4)).unwrap();
    assert_eq!(reply.1, Some(START));
    assert_eq!(activity.take_closed_link(Some("session")), Some(key));
    assert_eq!(finish(activity), (true, vec![]));
}

#[test]
fn queued_initiators_keep_every_original_start_and_digest() {
    for role in ["user", "toolResult"] {
        let mut journal = JournalActivity::default();
        journal.observe(&prompt("head", None, role, 0));
        journal.observe(&json!({"type":"label","id":"alias","parentId":"head"}));
        journal.observe(&prompt("tail", Some("alias"), role, 1));
        let open: Vec<_> = journal.pending_links(Some("s")).collect();
        let mut reply = answer("reply", "tail", 9);
        reply["message"]["timestamp"] = json!(START);
        assert_eq!(journal.observe(&reply).unwrap().1, Some(START));
        let (head, rest) = journal.take_closed_links(Some("s"));
        assert_eq!(open.len(), 2);
        assert_ne!(open[0].2, open[1].2);
        assert_eq!(head.as_ref(), Some(&open[0].2));
        assert_eq!(rest, [(START + 1, open[1].2.clone())]);
        assert_eq!(finish(journal), (true, vec![]));
    }
}

#[test]
fn a_bad_batch_never_consumes_a_valid_suffix() {
    for case in ["reversed", "sibling", "stream", "request", "early", "late"] {
        let mut journal = JournalActivity::default();
        let mut head = prompt("head", None, "user", if case == "reversed" { 3 } else { 0 });
        if case == "request" {
            head["requestId"] = json!("independent");
        }
        journal.observe(&head);
        if case == "stream" {
            let mut stream = answer("stream", "head", 1);
            stream["message"]["stopReason"] = json!("streaming");
            journal.observe(&stream);
        }
        if case == "sibling" {
            journal.observe(&prompt("sibling", Some("head"), "user", 1));
        }
        journal.observe(&prompt("middle", Some("head"), "toolResult", 1));
        journal.observe(&prompt("tail", Some("middle"), "toolResult", 2));
        let mut reply = answer("answer", "tail", if case == "late" { 1 } else { 5 });
        reply["message"]["timestamp"] = match case {
            "early" => json!(START - 1),
            "reversed" => json!(START + 2),
            _ => json!(START + 1),
        };
        let before: Vec<_> = journal.pending.iter().map(|turn| turn.serial).collect();
        journal.observe(&reply);
        assert!(journal.take_closed_links(Some("s")).0.is_none(), "{case}");
        assert!(
            journal.pending.iter().map(|turn| turn.serial).eq(before),
            "{case}"
        );
        assert!(!finish(journal).0, "{case}");
    }
}

#[test]
fn only_an_identified_codex_tool_result_can_sign() {
    let mut tool = prompt("tool", None, "toolResult", 0);
    let mut user = JournalActivity::default();
    user.observe(&prompt("tool", None, "user", 0));
    let mut journal = JournalActivity::default();
    journal.observe(&tool);
    let open = journal.pending_link(Some("s")).unwrap();
    assert_ne!(Some(&open), user.pending_link(Some("s")).as_ref());
    journal.observe(&answer("a", "tool", 3));
    assert_eq!(journal.take_closed_link(Some("s")), Some(open.2));

    tool.as_object_mut().unwrap().remove("id");
    let mut anonymous = JournalActivity::default();
    anonymous.observe(&tool);
    assert!(anonymous.pending_link(Some("s")).is_none());
    tool["requestId"] = json!("request");
    let mut request = JournalActivity::default();
    request.observe(&tool);
    let key = request.pending_link(Some("s")).unwrap().2;
    let mut reply = answer("a", "tool", 3);
    reply["parentId"] = Value::Null;
    reply["request_id"] = json!("request");
    request.observe(&reply);
    assert_eq!(request.take_closed_link(Some("s")), Some(key));
    tool["message"]["provider"] = Value::Null;
    let mut unknown = JournalActivity::default();
    unknown.observe(&tool);
    assert!(unknown.pending_link(Some("s")).is_none());
}
