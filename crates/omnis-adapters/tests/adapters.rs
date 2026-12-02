use std::{fs, path::Path};

use chrono::{DateTime, Utc};
use omnis_adapters::{
    AdapterRegistry, ClaudeAdapter, CodexAdapter, CursorCliAdapter, CursorIdeAdapter, GrokAdapter,
    HermesAdapter, LaunchTarget, OpenCodeAdapter, ProviderAdapter,
};
use omnis_ir::{EventKind, Provider, SessionRef};
use serde_json::Value;
use tempfile::TempDir;

const CLAUDE_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const CODEX_ID: &str = "44444444-4444-4444-8444-444444444444";
const CODEX_SUBAGENT_ID: &str = "55555555-5555-4555-8555-555555555555";

#[test]
fn claude_api_request_copies_do_not_add_turns_or_replace_the_reply() {
    let temporary = TempDir::new().unwrap();
    let transcript = concat!(
        r#"{"type":"user","uuid":"00000000-0000-0000-0000-000000000001","parentUuid":null,"message":{"content":"request"}}"#,
        "\n",
        r#"{"type":"api-request-blob","hash":"first","message":{"role":"user","content":"cached request"}}"#,
        "\n",
        r#"{"type":"assistant","uuid":"00000000-0000-0000-0000-000000000002","parentUuid":"00000000-0000-0000-0000-000000000001","message":{"content":"reply"}}"#,
        "\n",
        r#"{"type":"api-request-blob","hash":"last","message":{"role":"assistant","content":"cached reply"}}"#,
        "\n",
    );
    fs::write(
        temporary.path().join(format!("{CLAUDE_ID}.jsonl")),
        transcript,
    )
    .unwrap();
    let adapter = ClaudeAdapter::with_root(temporary.path());
    let session = SessionRef::new(Provider::Claude, CLAUDE_ID);
    for snapshot in [
        adapter.read_session(&session),
        adapter.preview_session(&session),
    ] {
        let snapshot = snapshot.unwrap();
        let texts: Vec<_> = snapshot
            .events
            .iter()
            .filter_map(|event| event.payload["text"].as_str())
            .collect();
        assert_eq!(texts, ["request", "reply"]);
    }
}

#[test]
fn claude_progress_records_do_not_hide_the_final_reply() {
    use std::io::{BufWriter, Write};

    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join(format!("{CLAUDE_ID}.jsonl"));
    let mut writer = BufWriter::new(fs::File::create(source).unwrap());
    let user = uuid::Uuid::from_u128(1);
    let reply = uuid::Uuid::from_u128(2);
    writeln!(
        writer,
        r#"{{"type":"user","uuid":"{user}","parentUuid":null,"message":{{"content":"request"}}}}"#
    )
    .unwrap();
    writeln!(writer, r#"{{"type":"assistant","uuid":"{reply}","parentUuid":"{user}","message":{{"content":"working"}}}}"#).unwrap();
    let mut parent = reply;
    for sequence in 3..100_004 {
        if sequence == 50_000 {
            let attachment = uuid::Uuid::from_u128(200_001);
            writeln!(
                writer,
                r#"{{"type":"attachment","uuid":"{attachment}","parentUuid":"{parent}"}}"#
            )
            .unwrap();
            writeln!(writer, r#"{{"type":"assistant","isSidechain":true,"message":{{"content":"worker reply"}}}}"#).unwrap();
            parent = attachment;
        }
        let id = uuid::Uuid::from_u128(sequence);
        writeln!(
            writer,
            r#"{{"type":"progress","uuid":"{id}","parentUuid":"{parent}"}}"#
        )
        .unwrap();
        parent = id;
    }
    writeln!(writer, r#"{{"type":"assistant","uuid":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1","parentUuid":"{parent}","message":{{"content":"finished"}}}}"#).unwrap();
    writer.flush().unwrap();
    let adapter = ClaudeAdapter::with_root(temporary.path());
    let session = SessionRef::new(Provider::Claude, CLAUDE_ID);
    for snapshot in [
        adapter.read_session(&session),
        adapter.preview_session(&session),
    ] {
        let snapshot = snapshot.expect("progress-heavy Claude session");
        let texts = snapshot
            .events
            .iter()
            .filter_map(|event| event.payload["text"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(texts, ["request", "working", "finished"]);
    }
}

#[test]
fn claude_sampled_preview_keeps_only_the_selected_tail_branch() {
    use std::io::Write;

    use serde_json::json;
    use uuid::Uuid;

    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join(format!("{CLAUDE_ID}.jsonl"));
    let mut file = fs::File::create(&source).unwrap();
    let id = Uuid::from_u128;
    let message = |role: &str, n, parent, text: &str| json!({"type": role, "uuid": id(n), "parentUuid": parent, "message": {"content": text}});
    let bridge = |kind, n, parent| json!({"type": kind, "uuid": id(n), "parentUuid": id(parent)});
    let padding = json!({"type": "progress", "padding": "x".repeat(4 * 1024 * 1024)});
    for record in [
        message("user", 1, None, "head"),
        message("assistant", 12, Some(id(1)), "first head reply"),
        message("assistant", 13, Some(id(1)), "abandoned head reply"),
        bridge("attachment", 14, 12),
        padding.clone(),
        message("user", 2, Some(id(14)), "middle request"),
        message("user", 3, Some(id(1)), "other request"),
        bridge("progress", 11, 1),
        padding,
        message("assistant", 4, Some(id(2)), "discarded reply"),
        bridge("attachment", 5, 3),
        message("assistant", 6, Some(id(5)), "other reply"),
        bridge("progress", 7, 2),
        bridge("attachment", 8, 7),
        message("assistant", 9, Some(id(8)), "selected reply"),
        bridge("progress", 10, 11),
    ] {
        writeln!(file, "{record}").unwrap();
    }
    let adapter = ClaudeAdapter::with_root(temporary.path());
    let session = SessionRef::new(Provider::Claude, CLAUDE_ID);
    for (budget, expected) in [
        (
            u64::MAX,
            vec![
                "head",
                "first head reply",
                "middle request",
                "selected reply",
            ],
        ),
        (1, vec!["selected reply"]),
    ] {
        let indexed = adapter
            .index_session(&session, Some(&source), budget)
            .unwrap();
        assert_eq!(indexed.source_complete, budget == u64::MAX);
        let text = indexed
            .snapshot
            .events
            .iter()
            .filter_map(|event| event.payload["text"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(text, expected);
    }
    // A tail link can identify a head branch directly, through an attachment.
    writeln!(file, "{}", bridge("progress", 15, 14)).unwrap();
    writeln!(
        file,
        "{}",
        message("user", 16, Some(id(15)), "explicit rewind")
    )
    .unwrap();
    let preview = adapter.preview_session(&session).unwrap();
    let text = preview
        .events
        .iter()
        .filter_map(|event| event.payload["text"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(text, ["head", "first head reply", "explicit rewind"]);
}

#[test]
fn claude_empty_or_sidechain_samples_cannot_classify_the_unread_middle() {
    use std::io::Write;

    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join(format!("{CLAUDE_ID}.jsonl"));
    let padding = " ".repeat(4 * 1024 * 1024);
    let adapter = ClaudeAdapter::with_root(temporary.path());
    let session = SessionRef::new(Provider::Claude, CLAUDE_ID);
    for edge in [
        "",
        r#"{"type":"assistant","isSidechain":true,"message":{"content":"worker"}}"#,
    ] {
        let mut file = fs::File::create(&source).unwrap();
        writeln!(file, "{edge}\n{padding}\n{{\"type\":\"user\",\"message\":{{\"content\":\"main request\"}}}}\n{padding}\n{edge}").unwrap();
        let full = adapter.read_session(&session).unwrap();
        assert_eq!(full.events[0].payload["text"], "main request");
        let sampled = adapter.preview_session(&session).unwrap();
        assert_eq!(sampled.events.len(), 1);
        assert_eq!(sampled.events[0].payload["native_history_unverified"], true);
    }
}

#[test]
fn claude_reports_malformed_records_and_an_incomplete_tail() {
    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join(format!("{CLAUDE_ID}.jsonl"));
    fs::write(source, b"{\"type\":\"user\",\"message\":{\"content\":\"question\"}}\nnot-json\n \t\r\n{\"type\":\"assistant\",\"message\":{\"content\":").unwrap();
    let adapter = ClaudeAdapter::with_root(temporary.path());
    let session = SessionRef::new(Provider::Claude, CLAUDE_ID);
    for snapshot in [
        adapter.read_session(&session),
        adapter.preview_session(&session),
    ] {
        let snapshot = snapshot.unwrap();
        assert_eq!(snapshot.events[0].payload["text"], "question");
        let notice = &snapshot.events.last().unwrap().payload;
        assert_eq!(notice["omitted_events"], 2);
        assert_eq!(notice["incomplete_final_record"], true);
    }
}

#[test]
fn claude_fixture_discovery_is_metadata_only_and_read_is_non_mutating() {
    let fixture = include_bytes!("fixtures/claude-session.jsonl");
    let temporary = TempDir::new().expect("temporary directory");
    let projects_root = temporary.path().join("projects");
    let project_directory = projects_root.join("encoded-project");
    fs::create_dir_all(&project_directory).expect("project fixture directory");
    fs::write(
        temporary.path().join("history.jsonl"),
        format!(
            "{{\"display\":\"not metadata\",\"project\":\"/workspace/demo\",\"sessionId\":\"{CLAUDE_ID}\",\"timestamp\":1767225600000}}\n"
        ),
    )
    .expect("Claude history index");
    let source = project_directory.join(format!("{CLAUDE_ID}.jsonl"));
    fs::write(&source, fixture).expect("Claude fixture");
    fs::write(project_directory.join("not-a-uuid.jsonl"), fixture).expect("invalid fixture");
    fs::write(
        project_directory.join("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb.jsonl"),
        b"malformed only\n\n",
    )
    .expect("empty fixture");

    let adapter = ClaudeAdapter::with_root(&projects_root);
    let sessions = adapter
        .list_sessions(Some(Path::new("/workspace/demo")))
        .expect("Claude discovery");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session.id, CLAUDE_ID);
    // The fixture's summary record outranks the history prompt.
    assert_eq!(sessions[0].title.as_deref(), Some("Synthetic fixture"));
    assert_eq!(sessions[0].event_count, 0);

    let before = fs::read(&source).expect("fixture before read");
    let snapshot = adapter
        .read_session(&SessionRef::new(Provider::Claude, CLAUDE_ID))
        .expect("Claude read");
    let after = fs::read(&source).expect("fixture after read");
    assert_eq!(before, after);
    assert_eq!(snapshot.events.last().unwrap().payload["omitted_events"], 1);
    let metadata = snapshot
        .events
        .iter()
        .find(|event| {
            event.source.raw_record_type.as_deref() == Some("omnisession.session_metadata")
        })
        .expect("Claude session metadata");
    assert_eq!(metadata.payload["model"], "claude-test");
    assert_eq!(metadata.payload["reasoning_mode"], "thinking");
    assert_eq!(metadata.payload["total_tokens"], 200);
    let reread = adapter
        .read_session(&SessionRef::new(Provider::Claude, CLAUDE_ID))
        .expect("Claude reread");
    assert_eq!(
        snapshot
            .events
            .iter()
            .map(|event| event.event_id)
            .collect::<Vec<_>>(),
        reread
            .events
            .iter()
            .map(|event| event.event_id)
            .collect::<Vec<_>>()
    );
    assert!(
        snapshot
            .events
            .iter()
            .all(|event| !event.payload.to_string().contains("not visible"))
    );
}

#[test]
fn codex_fixture_uses_source_metadata_and_newest_index_title() {
    let temporary = TempDir::new().expect("temporary directory");
    let old = temporary.path().join("old");
    let new = temporary.path().join("new");
    let sessions = temporary.path().join("sessions/2026/01/02");
    fs::create_dir_all(&sessions).expect("Codex session fixture directory");
    fs::write(
        sessions.join(format!("rollout-2026-01-02T00-00-00-{CODEX_ID}.jsonl")),
        include_str!("fixtures/codex-session.jsonl")
            .replace(r#""/workspace/old""#, &serde_json::to_string(&old).unwrap())
            .replace(r#""/workspace/new""#, &serde_json::to_string(&new).unwrap()),
    )
    .expect("Codex fixture");
    fs::write(
        sessions.join(format!(
            "rollout-2026-01-02T00-00-01-{CODEX_SUBAGENT_ID}.jsonl"
        )),
        format!(
            "{{\"timestamp\":\"2026-01-02T00:00:01Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{CODEX_SUBAGENT_ID}\",\"cwd\":\"/workspace/new\",\"agent_role\":\"fast_scan\"}}}}\n"
        ),
    )
    .expect("Codex subagent fixture");
    fs::write(
        temporary.path().join("session_index.jsonl"),
        format!(
            "{{\"id\":\"{CODEX_ID}\",\"thread_name\":\"Old title\",\"updated_at\":\"2026-01-01T00:00:00Z\"}}\n\
             {{\"id\":\"{CODEX_ID}\",\"thread_name\":\"New title\",\"updated_at\":\"2026-01-03T00:00:00Z\"}}\n"
        ),
    )
    .expect("Codex index fixture");

    let adapter = CodexAdapter::with_root(temporary.path());
    let discovered = adapter.list_sessions(Some(&old)).expect("Codex discovery");
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].title.as_deref(), Some("New title"));
    assert_eq!(discovered[0].event_count, 0);

    let snapshot = adapter
        .read_session(&SessionRef::new(Provider::Codex, CODEX_ID))
        .expect("Codex read");
    assert_eq!(snapshot.workspace.current_dir, new);
    assert_eq!(snapshot.events.len(), 6);
    let omission = snapshot.events.last().expect("malformed row notice");
    assert_eq!(
        omission.source.raw_record_type.as_deref(),
        Some("omnisession.codex_malformed_records")
    );
    assert_eq!(omission.payload["malformed_records"], 1);
    assert!(
        !snapshot
            .events
            .iter()
            .any(|event| event.payload["workspace_unknown"] == true)
    );
    assert_eq!(snapshot.events[0].kind, EventKind::MessageUser);
    assert_eq!(snapshot.events[1].kind, EventKind::MessageAssistant);
    assert_eq!(snapshot.events[2].kind, EventKind::ToolCompleted);
    let metadata = snapshot
        .events
        .iter()
        .filter(|event| {
            event.source.raw_record_type.as_deref() == Some("omnisession.session_metadata")
        })
        .collect::<Vec<_>>();
    assert_eq!(metadata.len(), 2);
    assert_eq!(metadata[0].payload["total_tokens"], 42_000);
    assert_eq!(metadata[1].payload["model"], "gpt-test");
    assert_eq!(metadata[1].payload["reasoning_mode"], "high");
    let rendered = serde_json::to_string(&snapshot).expect("serialize snapshot");
    assert!(!rendered.contains("must be omitted"));
    assert!(rendered.contains("sensitive synthetic output"));
    assert!(
        adapter.discovery_notes().is_empty(),
        "readable Codex fixtures should not warn: {:?}",
        adapter.discovery_notes()
    );
}

#[test]
fn codex_discovery_notes_when_jsonl_files_are_not_user_sessions() {
    let temporary = TempDir::new().expect("temporary directory");
    let sessions = temporary.path().join("sessions/2026/01/02");
    fs::create_dir_all(&sessions).expect("Codex session fixture directory");
    fs::write(
        sessions.join(format!(
            "rollout-2026-01-02T00-00-01-{CODEX_SUBAGENT_ID}.jsonl"
        )),
        format!(
            "{{\"timestamp\":\"2026-01-02T00:00:01Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{CODEX_SUBAGENT_ID}\",\"cwd\":\"/workspace/demo\",\"agent_role\":\"fast_scan\"}}}}\n"
        ),
    )
    .expect("Codex subagent fixture");
    fs::write(
        sessions.join("rollout-2026-01-02T00-00-02-not-a-session.jsonl"),
        "not-json\n",
    )
    .expect("malformed Codex fixture");

    let adapter = CodexAdapter::with_root(temporary.path());
    let discovered = adapter
        .list_sessions(None)
        .expect("Codex discovery of non-user files");
    assert!(discovered.is_empty());
    let notes = adapter.discovery_notes();
    assert!(
        notes
            .iter()
            .any(|note| note.contains("listed 0 user sessions") && note.contains("subagent")),
        "{notes:?}"
    );
}

#[test]
fn adapter_registry_returns_codex_discovery_notes() {
    let temporary = TempDir::new().expect("temporary directory");
    let sessions = temporary.path().join("sessions/2026/01/02");
    fs::create_dir_all(&sessions).expect("Codex session fixture directory");
    fs::write(
        sessions.join(format!("rollout-2026-01-02T00-00-00-{CODEX_ID}.jsonl")),
        include_bytes!("fixtures/codex-session.jsonl"),
    )
    .expect("Codex fixture");

    let mut registry = AdapterRegistry::new();
    registry.register(CodexAdapter::with_root(temporary.path()));
    let (discovered, notes) = registry
        .list_sessions_with_notes(Provider::Codex, None)
        .expect("registry discovery");
    assert_eq!(discovered.len(), 1);
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn codex_fork_candidates_require_recorded_parent_launch_window_and_workspace() {
    let temporary = TempDir::new().expect("temporary directory");
    let sessions = temporary.path().join("sessions/2026/01/02");
    fs::create_dir_all(&sessions).expect("Codex session fixture directory");
    let source = SessionRef::new(Provider::Codex, CODEX_ID);
    let workspace = temporary.path().join("demo");
    let other = temporary.path().join("other");
    let started_at = "2026-01-02T12:00:00Z"
        .parse::<DateTime<Utc>>()
        .expect("launch timestamp");
    let matching_id = "66666666-6666-4666-8666-666666666666";

    for (id, timestamp, cwd, agent_role, parent) in [
        (CODEX_ID, "2026-01-02T11:59:59Z", &workspace, None, None),
        (
            matching_id,
            "2026-01-02T12:00:01Z",
            &workspace,
            None,
            Some(CODEX_ID),
        ),
        (
            "55555555-5555-4555-8555-555555555555",
            "2026-01-02T12:00:01Z",
            &workspace,
            None,
            None,
        ),
        (
            "99999999-9999-4999-8999-999999999999",
            "2026-01-02T12:00:01Z",
            &workspace,
            None,
            Some(matching_id),
        ),
        (
            "77777777-7777-4777-8777-777777777777",
            "2026-01-02T12:00:02Z",
            &other,
            None,
            Some(CODEX_ID),
        ),
        (
            "88888888-8888-4888-8888-888888888888",
            "2026-01-02T12:00:03Z",
            &workspace,
            Some("worker"),
            Some(CODEX_ID),
        ),
    ] {
        fs::write(
            sessions.join(format!("rollout-2026-01-02T12-00-00-{id}.jsonl")),
            serde_json::json!({"timestamp":timestamp, "type":"session_meta",
                "payload":{"id":id, "cwd":cwd, "agent_role":agent_role, "forked_from_id":parent}})
            .to_string(),
        )
        .expect("Codex session fixture");
    }

    let candidates = CodexAdapter::with_root(temporary.path())
        .fork_candidates_created_since(&source, &workspace, started_at)
        .expect("Codex fork discovery");
    assert_eq!(candidates, [SessionRef::new(Provider::Codex, matching_id)]);
}

#[test]
fn codex_streams_large_tool_outputs_without_retaining_binary_data() {
    let temporary = TempDir::new().expect("temporary directory");
    let sessions = temporary.path().join("sessions/2026/01/02");
    fs::create_dir_all(&sessions).expect("Codex session fixture directory");
    let source = sessions.join(format!("rollout-2026-01-02T00-00-00-{CODEX_ID}.jsonl"));
    let image = format!(
        "data:image/png;base64,{}secret-image-tail",
        "A".repeat(2 * 1024 * 1024)
    );
    let records = [
        serde_json::json!({
            "timestamp": "2026-01-02T00:00:00Z",
            "type": "session_meta",
            "payload": {"id": CODEX_ID, "cwd": "/workspace/demo"},
        }),
        serde_json::json!({
            "timestamp": "2026-01-02T00:00:01Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "before image"}],
            },
        }),
        serde_json::json!({
            "timestamp": "2026-01-02T00:00:02Z",
            "type": "response_item",
            "payload": {
                "type": "custom_tool_call_output",
                "call_id": "call-image",
                "output": [
                    {"type": "input_text", "text": "image result"},
                    {"type": "input_image", "image_url": image},
                ],
            },
        }),
        serde_json::json!({
            "timestamp": "2026-01-02T00:00:03Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "after image"}],
            },
        }),
    ];
    let fixture = records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&source, fixture).expect("large Codex fixture");

    let snapshot = CodexAdapter::with_root(temporary.path())
        .read_session(&SessionRef::new(Provider::Codex, CODEX_ID))
        .expect("streamed Codex read");

    assert_eq!(
        snapshot
            .events
            .iter()
            .map(|event| &event.kind)
            .collect::<Vec<_>>(),
        [
            &EventKind::MessageUser,
            &EventKind::ToolCompleted,
            &EventKind::MessageAssistant,
        ]
    );
    assert_eq!(snapshot.events[1].payload["call_id"], "call-image");
    assert_eq!(
        snapshot.events[1].payload["output"][1]["image_url"]["content_omitted"],
        true
    );
    let rendered = serde_json::to_string(&snapshot).expect("serialize snapshot");
    assert!(rendered.contains("image result"));
    assert!(!rendered.contains("secret-image-tail"));
}

#[test]
fn exact_reads_find_sessions_created_after_discovery_cache() {
    let temporary = TempDir::new().expect("temporary directory");
    let claude_root = temporary.path().join("claude/projects/workspace");
    fs::create_dir_all(&claude_root).expect("Claude project directory");
    let claude = ClaudeAdapter::with_root(temporary.path().join("claude/projects"));
    assert!(
        claude
            .list_sessions(None)
            .expect("empty Claude index")
            .is_empty()
    );
    fs::write(
        claude_root.join(format!("{CLAUDE_ID}.jsonl")),
        format!(
            "{{\"type\":\"user\",\"sessionId\":\"{CLAUDE_ID}\",\"cwd\":\"/workspace/demo\",\"message\":{{\"role\":\"user\",\"content\":\"late Claude session\"}}}}\n"
        ),
    )
    .expect("late Claude session");
    assert_eq!(
        claude
            .read_session(&SessionRef::new(Provider::Claude, CLAUDE_ID))
            .expect("late Claude read")
            .events
            .len(),
        1
    );

    let codex_root = temporary.path().join("codex");
    let codex_sessions = codex_root.join("sessions/2026/01/02");
    fs::create_dir_all(&codex_sessions).expect("Codex session directory");
    let codex = CodexAdapter::with_root(&codex_root);
    assert!(
        codex
            .list_sessions(None)
            .expect("empty Codex index")
            .is_empty()
    );
    fs::write(
        codex_sessions.join(format!("rollout-2026-01-02T00-00-00-{CODEX_ID}.jsonl")),
        format!(
            "{{\"timestamp\":\"2026-01-02T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{CODEX_ID}\",\"cwd\":\"/workspace/demo\"}}}}\n{{\"timestamp\":\"2026-01-02T00:00:01Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"late Codex session\"}}]}}}}\n"
        ),
    )
    .expect("late Codex session");
    assert_eq!(
        codex
            .read_session(&SessionRef::new(Provider::Codex, CODEX_ID))
            .expect("late Codex read")
            .events
            .len(),
        1
    );
}

#[test]
fn cursor_search_clocks_follow_recorded_update_or_creation() {
    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    let database = create_cursor_ide_fixture(temporary.path(), &workspace);
    let cli_root = temporary.path().join("chats");
    let cli_session = cli_root.join("bucket").join("sample");
    fs::create_dir_all(&cli_session).unwrap();
    let cli = CursorCliAdapter::with_root(cli_root);
    let ide = CursorIdeAdapter::with_root(temporary.path());
    let connection = rusqlite::Connection::open(database).unwrap();

    for (updated, created) in [
        (Some(1_700_000_001), Some(1_700_000_000)),
        (None, Some(1_700_000_000)),
        (None, None),
    ] {
        fs::write(
            cli_session.join("meta.json"),
            serde_json::json!({
                "id": "sample",
                "updatedAt": "unknown", "updatedAtMs": updated.map(|seconds| seconds * 1000),
                "createdAt": null, "createdAtMs": created.map(|seconds| seconds * 1000),
            })
            .to_string(),
        )
        .unwrap();
        connection
            .execute(
                "UPDATE composerHeaders SET lastUpdatedAt = ?1, createdAt = ?2, value = ?3",
                rusqlite::params![
                    updated,
                    created,
                    r#"{"updatedAt":"unknown","lastUpdatedAt":null,"createdAt":null}"#
                ],
            )
            .unwrap();
        let expected = updated
            .or(created)
            .and_then(|seconds| DateTime::from_timestamp(seconds, 0));
        for adapter in [&cli as &dyn ProviderAdapter, &ide] {
            let session = adapter.list_sessions(None).unwrap().remove(0);
            assert_eq!(session.updated_at, expected);
            assert_eq!(
                session.updated_at_approximate,
                updated.is_none() && created.is_some()
            );
            let (snapshot, search_time) = adapter
                .read_for_search(&session.session, None, true)
                .unwrap();
            assert_eq!(search_time, expected.unwrap_or(DateTime::<Utc>::UNIX_EPOCH));
            if updated.is_none() {
                assert_ne!(snapshot.captured_at, search_time);
            }
        }
    }
}

#[test]
fn cursor_ide_streams_full_trajectory_without_reading_item_table() {
    let temporary = TempDir::new().expect("temporary directory");
    let workspace = temporary.path().join("workspace");
    let database = create_cursor_ide_fixture(temporary.path(), &workspace);
    let before = fs::read(&database).expect("database before read");

    let adapter = CursorIdeAdapter::with_root(temporary.path());
    let sessions = adapter
        .list_sessions(Some(&workspace))
        .expect("Cursor IDE discovery");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session.id, "root-composer");
    assert_eq!(sessions[0].title.as_deref(), Some("Root composer"));

    let snapshot = adapter
        .read_session(&SessionRef::new(Provider::CursorIde, "root-composer"))
        .expect("Cursor IDE metadata read");
    assert_eq!(snapshot.events.len(), 7);
    assert_eq!(snapshot.events[0].kind, EventKind::ProviderEvent);
    assert_eq!(snapshot.events[0].payload["storage"], "opaque");
    assert_eq!(snapshot.events[1].payload["storage"], "cursor_disk_kv");
    assert_eq!(snapshot.events[2].kind, EventKind::MessageUser);
    assert_eq!(snapshot.events[2].payload["text"], "Question");
    assert_eq!(snapshot.events[3].kind, EventKind::MessageAssistant);
    assert_eq!(snapshot.events[3].payload["text"], "Answer");
    assert_eq!(snapshot.events[4].kind, EventKind::ToolCompleted);
    assert_eq!(
        snapshot.events[4].replay_policy,
        omnis_ir::ReplayPolicy::HistoricalOnly
    );
    assert_eq!(snapshot.events[5].kind, EventKind::CheckpointCreated);
    assert_eq!(snapshot.events[5].payload["content"], "omitted");
    assert_eq!(snapshot.events[6].kind, EventKind::FilePatch);
    assert_eq!(snapshot.events[6].payload["content"], "omitted");
    assert_eq!(
        fs::read(&database).expect("database after read"),
        before,
        "read-only adapter changed native database"
    );
}

#[test]
fn cursor_ide_recovers_messages_from_blob_json_that_the_ide_cannot_load() {
    use omnis_ir::FidelityStatus;

    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    let database = create_cursor_ide_fixture(temporary.path(), &workspace);
    let connection = rusqlite::Connection::open(database).unwrap();
    let adapter = CursorIdeAdapter::with_root(temporary.path());
    let session = SessionRef::new(Provider::CursorIde, "root-composer");
    for (key, complete, some_native_messages, tools_preserved) in [
        (None, true, false, true),
        (
            Some("bubbleId:root-composer:assistant-1"),
            false,
            true,
            true,
        ),
        (Some("bubbleId:root-composer:tool-1"), false, true, false),
        (Some("composerData:root-composer"), false, false, false),
    ] {
        if let Some(key) = key {
            connection
                .execute(
                    "UPDATE cursorDiskKV SET value=CAST(value AS BLOB) WHERE key=?1",
                    [key],
                )
                .unwrap();
        }
        let snapshot = adapter.read_session(&session).unwrap();
        let report = omnis_core::build_cursor_workspace_report(&snapshot, true);
        let preserved = |name| {
            report
                .entries
                .iter()
                .any(|entry| entry.feature == name && entry.status == FidelityStatus::Preserved)
        };
        assert_eq!(preserved("Native conversation"), complete);
        assert_eq!(preserved("Available native messages"), some_native_messages);
        assert_eq!(preserved("Tool history"), tools_preserved);
        assert_eq!(snapshot.events[2].payload["text"], "Question");
        assert_eq!(snapshot.events[3].payload["text"], "Answer");
        assert!(!omnis_core::import_trajectory(&snapshot).truncated);
    }
}

#[test]
fn cursor_ide_distinguishes_missing_storage_from_unreadable_composer_json() {
    use omnis_ir::FidelityStatus;

    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    let database = create_cursor_ide_fixture(temporary.path(), &workspace);
    let adapter = CursorIdeAdapter::with_root(temporary.path());
    let session = SessionRef::new(Provider::CursorIde, "root-composer");
    let connection = rusqlite::Connection::open(database).unwrap();
    for (change, feature, expected) in [
        (
            "UPDATE cursorDiskKV SET value='{' WHERE key='composerData:root-composer'",
            "Unverified native conversation records",
            FidelityStatus::Unsupported,
        ),
        (
            "DROP TABLE cursorDiskKV",
            "Missing native conversation records",
            FidelityStatus::Omitted,
        ),
    ] {
        connection.execute_batch(change).unwrap();
        let snapshot = adapter.read_session(&session).unwrap();
        let report = omnis_core::build_cursor_workspace_report(&snapshot, true);
        let entry = |name| {
            report
                .entries
                .iter()
                .find(|entry| entry.feature == name)
                .unwrap()
        };
        assert_eq!(entry(feature).status, expected);
        let guidance = entry("Exact chat selection").detail.as_deref().unwrap();
        assert!(guidance.contains("omni export"), "{guidance}");
        assert!(!guidance.contains("Show Chat History"), "{guidance}");
    }
}

#[test]
fn cursor_ide_routes_by_storage_mapping_over_conflicting_header_metadata() {
    let temporary = TempDir::new().expect("temporary directory");
    let workspace = temporary.path().join("workspace-a");
    let conflicting_workspace = temporary.path().join("workspace-b");
    let database = create_cursor_ide_fixture(temporary.path(), &workspace);
    fs::create_dir_all(&conflicting_workspace).expect("conflicting workspace fixture");
    set_cursor_ide_header_value(
        &database,
        &serde_json::json!({
            "composerId": "forged-composer-id",
            "name": "Root composer",
            "workspacePath": conflicting_workspace,
            "workspaceId": "forged-workspace-id",
        }),
    );
    let before = fs::read(&database).expect("database before read");

    let adapter = CursorIdeAdapter::with_root(temporary.path());
    let sessions = adapter
        .list_sessions(Some(&workspace))
        .expect("Cursor IDE discovery for mapped workspace");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session.id, "root-composer");
    assert!(
        adapter
            .list_sessions(Some(&conflicting_workspace))
            .expect("Cursor IDE discovery for conflicting workspace")
            .is_empty(),
        "conflicting metadata must not route the session to its alternate path"
    );
    let snapshot = adapter
        .read_session(&SessionRef::new(Provider::CursorIde, "root-composer"))
        .expect("Cursor IDE read uses the storage workspace mapping");
    assert_eq!(snapshot.workspace.root, workspace);
    assert_eq!(snapshot.events.len(), 7);
    assert_eq!(
        snapshot.events[0].payload["metadata"]["workspace"],
        serde_json::json!(workspace)
    );
    assert_eq!(
        snapshot.events[0].payload["metadata"]["composerId"],
        "root-composer"
    );
    assert_eq!(
        snapshot.events[0].payload["metadata"]["declared_workspace"],
        serde_json::json!(conflicting_workspace)
    );
    assert_eq!(
        snapshot.events[0].payload["metadata"]["declared_workspace_id"],
        "forged-workspace-id"
    );
    assert_eq!(
        snapshot.events[0].payload["metadata"]["declared_composer_id"],
        "forged-composer-id"
    );
    assert_eq!(
        fs::read(&database).expect("database after read"),
        before,
        "read-only adapter changed native database"
    );
}

#[test]
fn cursor_ide_checks_the_native_workspace_key_from_the_composer_row() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    let database = create_cursor_ide_fixture(root.path(), &workspace);
    let adapter = CursorIdeAdapter::with_root(root.path());
    let session = SessionRef::new(Provider::CursorIde, "root-composer");
    let snapshot = || adapter.read_session(&session).unwrap();
    let check = |path: &Path| omnis_adapters::validate_cursor_workspace_identity(&snapshot(), path);
    assert!(!check(&workspace).unwrap());

    let id = omnis_adapters::cursor_workspace_id(&workspace).unwrap();
    let storage = root.path().join("workspaceStorage");
    fs::rename(storage.join("ws-fixture"), storage.join(&id)).unwrap();
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute("UPDATE composerHeaders SET workspaceId=?1", [&id])
        .unwrap();
    assert!(check(&workspace).unwrap());
    let other = root.path().join("other");
    fs::create_dir(&other).unwrap();
    assert!(check(&other).is_err());

    let config = root.path().join("Team.code-workspace");
    fs::write(&config, r#"{"folders":[]}"#).unwrap();
    assert!(check(&config).is_err());
    let file_key = omnis_adapters::cursor_workspace_id(&config).unwrap();
    fs::rename(&config, root.path().join("previous.code-workspace")).unwrap();
    fs::write(&config, r#"{"folders":[{"path":"workspace"}]}"#).unwrap();
    assert_eq!(
        omnis_adapters::cursor_workspace_id(&config).unwrap(),
        file_key
    );
    connection
        .execute("UPDATE composerHeaders SET workspaceId=NULL", [])
        .unwrap();
    set_cursor_ide_header_value(
        &database,
        &serde_json::json!({
            "workspaceIdentifier": {"id":file_key,"configPath":{"scheme":"file","path":config}}
        }),
    );
    assert_eq!(snapshot().workspace.root, config);
    assert!(check(&config).unwrap());
    set_cursor_ide_header_value(
        &database,
        &serde_json::json!({
            "workspaceIdentifier": {"id":id,"uri":{"scheme":"vscode-remote","authority":"synthetic","path":workspace}}
        }),
    );
    assert!(snapshot().workspace.root.as_os_str().is_empty());
    assert!(check(&workspace).is_err());
}

#[test]
fn cursor_ide_uses_header_workspace_path_when_storage_mapping_is_missing() {
    let temporary = TempDir::new().expect("temporary directory");
    let workspace = temporary.path().join("workspace");
    let database = create_cursor_ide_fixture(temporary.path(), &workspace);
    fs::remove_file(
        temporary
            .path()
            .join("workspaceStorage/ws-fixture/workspace.json"),
    )
    .expect("remove optional workspace mapping");
    set_cursor_ide_header_value(
        &database,
        &serde_json::json!({
            "name": "Root composer",
            "workspacePath": workspace,
        }),
    );

    let adapter = CursorIdeAdapter::with_root(temporary.path());
    let sessions = adapter
        .list_sessions(Some(&workspace))
        .expect("Cursor IDE discovery without workspace mapping");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session.id, "root-composer");
    let snapshot = adapter
        .read_session(&SessionRef::new(Provider::CursorIde, "root-composer"))
        .expect("Cursor IDE read without workspace mapping");
    assert_eq!(snapshot.workspace.root, workspace);
    assert_eq!(snapshot.events.len(), 7);
}

#[test]
fn cursor_ide_keeps_conflicted_unmapped_session_readable_without_workspace_routing() {
    for (row_workspace_id, declared_workspace_id) in [
        (Some("ws-fixture"), serde_json::json!("stale-workspace-id")),
        (
            None,
            serde_json::json!({ "opaque": "synthetic-workspace-claim" }),
        ),
    ] {
        let temporary = TempDir::new().expect("temporary directory");
        let workspace = temporary.path().join("workspace");
        let database = create_cursor_ide_fixture(temporary.path(), &workspace);
        rusqlite::Connection::open(&database)
            .expect("open synthetic database")
            .execute(
                "UPDATE composerHeaders SET workspaceId = ?1",
                [row_workspace_id],
            )
            .expect("set SQL workspace identity");
        fs::remove_file(
            temporary
                .path()
                .join("workspaceStorage/ws-fixture/workspace.json"),
        )
        .expect("remove optional workspace mapping");
        set_cursor_ide_header_value(
            &database,
            &serde_json::json!({
                "composerId": "stale-composer-id",
                "name": "Root composer",
                "workspacePath": workspace,
                "workspaceId": declared_workspace_id,
            }),
        );
        let before = fs::read(&database).expect("database before read");

        let adapter = CursorIdeAdapter::with_root(temporary.path());
        let sessions = adapter
            .list_sessions(None)
            .expect("unfiltered Cursor IDE discovery");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session.id, "root-composer");
        assert!(
            adapter
                .list_sessions(Some(&workspace))
                .expect("workspace-filtered Cursor IDE discovery")
                .is_empty(),
            "unresolved conflicting identity must not route to the declared path"
        );

        let snapshot = adapter
            .read_session(&SessionRef::new(Provider::CursorIde, "root-composer"))
            .expect("SQL composer identity remains directly readable");
        assert!(snapshot.workspace.root.as_os_str().is_empty());
        assert_eq!(snapshot.events.len(), 7);
        assert!(snapshot.events[0].payload["metadata"]["workspace"].is_null());
        assert_eq!(
            snapshot.events[0].payload["metadata"]["declared_workspace"],
            serde_json::json!(workspace)
        );
        assert_eq!(
            snapshot.events[0].payload["metadata"]["declared_workspace_id"],
            declared_workspace_id
        );
        assert_eq!(
            snapshot.events[0].payload["metadata"]["declared_composer_id"],
            "stale-composer-id"
        );
        assert_eq!(
            fs::read(&database).expect("database after read"),
            before,
            "read-only adapter changed native database"
        );
    }
}

#[test]
fn cursor_ide_reads_a_conversation_with_an_oversized_bubble_as_an_omission() {
    let temporary = TempDir::new().expect("temporary directory");
    let workspace = temporary.path().join("workspace");
    let database = create_cursor_ide_fixture(temporary.path(), &workspace);
    // Past the 16 MiB record limit, such as a bubble holding a huge tool result.
    let oversized = serde_json::json!({
        "_v": 3,
        "bubbleId": "assistant-1",
        "type": 2,
        "text": "x".repeat(16 * 1024 * 1024 + 1)
    })
    .to_string();
    rusqlite::Connection::open(&database)
        .and_then(|connection| {
            connection.execute(
                "UPDATE cursorDiskKV SET value = ?1 WHERE key = ?2",
                rusqlite::params![oversized, "bubbleId:root-composer:assistant-1"],
            )
        })
        .expect("oversized bubble fixture");

    let snapshot = CursorIdeAdapter::with_root(temporary.path())
        .read_session(&SessionRef::new(Provider::CursorIde, "root-composer"))
        .expect("conversation with an oversized bubble stays readable");

    assert_eq!(snapshot.events[2].payload["text"], "Question");
    let omitted = &snapshot.events[3].payload;
    assert_eq!(omitted["reason"], "oversized_bubble");
    assert_eq!(omitted["bubble_id"], "assistant-1");
    assert_eq!(omitted["opaque_bytes"], oversized.len());
    assert_eq!(snapshot.events[4].kind, EventKind::ToolCompleted);
}

#[test]
fn cursor_ide_reads_conversation_headers_from_chunks() {
    let temporary = TempDir::new().expect("temporary directory");
    let workspace = temporary.path().join("workspace");
    let database = create_cursor_ide_fixture(temporary.path(), &workspace);
    let connection = rusqlite::Connection::open(&database).expect("fixture database");
    let adapter = CursorIdeAdapter::with_root(temporary.path());
    let session = SessionRef::new(Provider::CursorIde, "root-composer");
    let root: Value = connection
        .query_row(
            "SELECT value FROM cursorDiskKV WHERE key = 'composerData:root-composer'",
            [],
            |row| row.get::<_, String>(0),
        )
        .map(|value| serde_json::from_str(&value).expect("composer root"))
        .expect("composer data fixture");
    let headers = root["fullConversationHeadersOnly"].clone();
    let set_log = |log: Value| {
        let mut root = root.clone();
        root["_v"] = 18.into();
        root["fullConversationHeadersOnly"] = serde_json::json!([]);
        root["headerLog"] = log;
        connection
            .execute(
                "UPDATE cursorDiskKV SET value = ?1 WHERE key = 'composerData:root-composer'",
                [root.to_string()],
            )
            .expect("chunked composer root");
    };
    let log = |count: usize| {
        serde_json::json!({
            "chunkSize": 2, "chunkCount": 2, "count": count, "generation": "generation-1"
        })
    };
    for (index, chunk) in [
        serde_json::json!([headers[0], headers[1]]),
        // Cursor drops a header that an earlier chunk already lists.
        serde_json::json!([headers[1], headers[2]]),
    ]
    .into_iter()
    .enumerate()
    {
        connection
            .execute(
                "INSERT INTO cursorDiskKV(key, value) VALUES (?1, ?2)",
                rusqlite::params![
                    format!("composerConvHeaders:root-composer:{index:06}"),
                    chunk.to_string()
                ],
            )
            .expect("header chunk fixture");
    }

    set_log(log(3));
    let snapshot = adapter
        .read_session(&session)
        .expect("chunked conversation");
    assert_eq!(snapshot.events[1].payload["message_headers"], 3);
    assert_eq!(snapshot.events[2].payload["text"], "Question");
    assert_eq!(snapshot.events[3].payload["text"], "Answer");
    assert_eq!(snapshot.events[4].kind, EventKind::ToolCompleted);
    assert!(!omnis_core::import_trajectory(&snapshot).truncated);

    set_log(log(2));
    let snapshot = adapter
        .read_session(&session)
        .expect("bounded conversation");
    assert_eq!(snapshot.events[1].payload["message_headers"], 2);
    assert!(
        snapshot
            .events
            .iter()
            .all(|event| event.kind != EventKind::ToolCompleted)
    );

    let unsupported = serde_json::json!({"chunkSize": 0, "chunkCount": 2, "count": 3});
    connection
        .execute(
            "UPDATE cursorDiskKV SET value = '[{}]' WHERE key LIKE 'composerConvHeaders:%:000001'",
            [],
        )
        .expect("damaged header chunk fixture");
    for (log, reason) in [
        (log(3), "missing_conversation_headers"),
        (unsupported, "unsupported_header_log"),
    ] {
        set_log(log);
        let snapshot = adapter
            .read_session(&session)
            .expect("damaged conversation");
        assert!(
            snapshot
                .events
                .iter()
                .any(|event| event.payload["reason"] == reason)
        );
        assert!(
            omnis_core::import_trajectory(&snapshot).truncated,
            "{reason}"
        );
    }
}

#[test]
fn cursor_ide_reads_a_conversation_with_null_checkpoint_and_diff_values() {
    let temporary = TempDir::new().expect("temporary directory");
    let workspace = temporary.path().join("workspace");
    let database = create_cursor_ide_fixture(temporary.path(), &workspace);
    let connection = rusqlite::Connection::open(&database).expect("fixture database");
    let adapter = CursorIdeAdapter::with_root(temporary.path());
    let session = SessionRef::new(Provider::CursorIde, "root-composer");
    let stored_bytes = |snapshot: &omnis_ir::CanonicalSnapshot| {
        [EventKind::CheckpointCreated, EventKind::FilePatch].map(|kind| {
            snapshot
                .events
                .iter()
                .find(|event| event.kind == kind)
                .expect("documentary record")
                .payload["stored_bytes"]
                .clone()
        })
    };
    for (value, expected) in [(None, Value::Null), (Some("é"), serde_json::json!(2))] {
        connection
            .execute(
                "UPDATE cursorDiskKV SET value = ?1 \
                 WHERE key LIKE 'checkpointId:%' OR key LIKE 'codeBlockDiff:%'",
                [value],
            )
            .expect("documentary values");
        let snapshot = adapter
            .read_session(&session)
            .expect("conversation with an empty documentary record");
        assert_eq!(snapshot.events[2].payload["text"], "Question");
        assert_eq!(
            stored_bytes(&snapshot),
            [expected.clone(), expected.clone()]
        );
    }
}

#[test]
fn cursor_ide_tool_bubbles_import_as_native_tool_records() {
    let temporary = TempDir::new().expect("temporary directory");
    let workspace = temporary.path().join("workspace");
    let database = create_cursor_ide_fixture(temporary.path(), &workspace);
    let connection = rusqlite::Connection::open(&database).expect("fixture database");
    let session = SessionRef::new(Provider::CursorIde, "root-composer");
    let tools = |fields: Value| {
        let mut bubble = serde_json::json!({
            "bubbleId": "tool-1", "type": 2, "text": "", "toolFormerData": {
                "toolCallId": "call-1", "name": "read_file", "toolCallBinary": "AAAA",
                "rawArgs": r#"{"path":"src/lib.rs"}"#
            }
        });
        for (key, value) in fields.as_object().expect("tool fields") {
            bubble["toolFormerData"][key] = value.clone();
        }
        connection
            .execute(
                "UPDATE cursorDiskKV SET value = ?1 WHERE key = 'bubbleId:root-composer:tool-1'",
                [bubble.to_string()],
            )
            .expect("tool bubble fixture");
        let snapshot = CursorIdeAdapter::with_root(temporary.path())
            .read_session(&session)
            .expect("tool conversation");
        assert_eq!(
            snapshot.events[4].payload["tool_former_data"]["toolCallBinary"],
            Value::Null
        );
        omnis_core::native_trajectory_signature(&omnis_core::import_trajectory(&snapshot))
            .into_iter()
            .filter(|item| matches!(item, omnis_core::NativeTrajectoryItem::Tool { .. }))
            .collect::<Vec<_>>()
    };
    let pair = |output: &str, is_error| omnis_core::NativeTrajectoryItem::Tool {
        call_id: String::new(),
        name: "hist_cursor-ide_read_file".to_owned(),
        input: serde_json::json!({"path": "src/lib.rs"}),
        output: output.to_owned(),
        is_error,
    };
    assert_eq!(
        tools(serde_json::json!({"status": "completed", "result": "contents"})),
        [pair("contents", false)]
    );
    assert_eq!(
        tools(serde_json::json!({"status": "error", "error": "missing"})),
        [pair("missing", true)]
    );
    // Without a stored result, the call stays documentary.
    assert_eq!(tools(serde_json::json!({"status": "completed"})), []);
    assert_eq!(
        tools(serde_json::json!({"status": "cancelled", "result": "part"})),
        []
    );
}

fn create_cursor_ide_fixture(root: &Path, workspace: &Path) -> std::path::PathBuf {
    let global_storage = root.join("globalStorage");
    let workspace_storage = root.join("workspaceStorage/ws-fixture");
    fs::create_dir_all(workspace).expect("workspace fixture");
    fs::create_dir_all(&global_storage).expect("global storage fixture");
    fs::create_dir_all(&workspace_storage).expect("workspace storage fixture");
    fs::write(
        workspace_storage.join("workspace.json"),
        serde_json::json!({"folder": format!("file://{}", workspace.display())}).to_string(),
    )
    .expect("workspace mapping");
    let database = global_storage.join("state.vscdb");
    let connection = rusqlite::Connection::open(&database).expect("fixture database");
    connection
        .execute_batch(
            "CREATE TABLE composerHeaders (
                composerId TEXT PRIMARY KEY,
                workspaceId TEXT,
                createdAt INTEGER,
                lastUpdatedAt INTEGER,
                isArchived INTEGER,
                isSubagent INTEGER,
                recency INTEGER,
                checkpointAt INTEGER,
                value TEXT
             ); \
             CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value BLOB); \
             CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);",
        )
        .expect("fixture schema");
    connection
        .execute(
            "INSERT INTO composerHeaders(
                composerId, workspaceId, createdAt, lastUpdatedAt,
                isArchived, isSubagent, recency, checkpointAt, value
             ) VALUES (?1, ?2, ?3, ?4, 0, 0, ?4, ?4, ?5)",
            rusqlite::params![
                "root-composer",
                "ws-fixture",
                1_767_225_600_i64,
                1_767_225_601_i64,
                serde_json::json!({"name": "Root composer"}).to_string()
            ],
        )
        .expect("native composer header");
    connection
        .execute(
            "INSERT INTO ItemTable(key, value) VALUES (?1, ?2)",
            rusqlite::params![
                "composer.composerData",
                serde_json::json!({
                    "composerHeaders": [{
                        "composerId": "must-not-be-read",
                        "workspacePath": workspace
                    }]
                })
                .to_string()
            ],
        )
        .expect("composer headers");
    insert_cursor_ide_trajectory(&connection);
    drop(connection);
    database
}

fn set_cursor_ide_header_value(database: &Path, value: &Value) {
    rusqlite::Connection::open(database)
        .and_then(|connection| {
            connection.execute(
                "UPDATE composerHeaders SET value = ?1 WHERE composerId = ?2",
                rusqlite::params![value.to_string(), "root-composer"],
            )
        })
        .expect("update synthetic Cursor IDE header");
}

fn insert_cursor_ide_trajectory(connection: &rusqlite::Connection) {
    let root = serde_json::json!({
        "_v": 17,
        "composerId": "root-composer",
        "name": "Root composer",
        "createdAt": 1_767_225_600_000_i64,
        "lastUpdatedAt": 1_767_225_601_000_i64,
        "latestCheckpointId": "checkpoint-fixture",
        "fullConversationHeadersOnly": [
            {"bubbleId": "human-1", "type": 1, "createdAt": "2026-01-02T00:00:00Z"},
            {"bubbleId": "assistant-1", "type": 2, "createdAt": "2026-01-02T00:00:01Z"},
            {"bubbleId": "tool-1", "type": 2, "createdAt": "2026-01-02T00:00:02Z"}
        ],
        "codeBlockData": {
            "src/lib.rs": {
                "block-1": {
                    "diffId": "diff-fixture",
                    "bubbleId": "assistant-1",
                    "version": 1,
                    "status": "completed"
                }
            }
        }
    });
    connection
        .execute(
            "INSERT INTO cursorDiskKV(key, value) VALUES (?1, ?2)",
            rusqlite::params!["composerData:root-composer", root.to_string()],
        )
        .expect("composer data fixture");
    for (key, value) in [
        (
            "bubbleId:root-composer:human-1",
            serde_json::json!({"_v": 3, "bubbleId": "human-1", "type": 1, "text": "Question"}),
        ),
        (
            "bubbleId:root-composer:assistant-1",
            serde_json::json!({"_v": 3, "bubbleId": "assistant-1", "type": 2, "text": "Answer"}),
        ),
        (
            "bubbleId:root-composer:tool-1",
            serde_json::json!({
                "_v": 3,
                "bubbleId": "tool-1",
                "type": 2,
                "text": "",
                "toolFormerData": {
                    "toolCallId": "call-1",
                    "name": "read_file",
                    "status": "completed",
                    "result": {"summary": "historical result"}
                }
            }),
        ),
        (
            "checkpointId:root-composer:checkpoint-fixture",
            serde_json::json!({"files": {"src/lib.rs": "omitted checkpoint body"}}),
        ),
        (
            "codeBlockDiff:root-composer:diff-fixture",
            serde_json::json!({"originalModelDiffWrtV0": ["omitted diff body"]}),
        ),
    ] {
        connection
            .execute(
                "INSERT INTO cursorDiskKV(key, value) VALUES (?1, ?2)",
                rusqlite::params![key, value.to_string()],
            )
            .expect("trajectory fixture");
    }
}

#[test]
fn native_launch_arguments_match_provider_contracts() {
    let target = LaunchTarget::default();
    let claude = ClaudeAdapter::with_root("missing");
    let claude_plan = claude
        .launch_plan(&SessionRef::new(Provider::Claude, CLAUDE_ID), &target)
        .expect("Claude launch plan");
    assert_eq!(claude_plan.args, ["--resume", CLAUDE_ID, "--fork-session"]);

    let codex = CodexAdapter::with_root("missing");
    let codex_plan = codex
        .launch_plan(&SessionRef::new(Provider::Codex, CODEX_ID), &target)
        .expect("Codex launch plan");
    assert_eq!(codex_plan.args, ["fork", CODEX_ID]);

    let grok = GrokAdapter::with_root("missing");
    let grok_plan = grok
        .launch_plan(&SessionRef::new(Provider::Grok, "grok-id"), &target)
        .expect("Grok launch plan");
    assert_eq!(grok_plan.args, ["--resume", "grok-id", "--fork-session"]);

    let hermes = HermesAdapter::with_root("missing");
    let hermes_plan = hermes
        .launch_plan(
            &SessionRef::new(Provider::Hermes, "hermes-id"),
            &LaunchTarget {
                fork: false,
                ..LaunchTarget::default()
            },
        )
        .expect("Hermes launch plan");
    assert_eq!(hermes_plan.args, ["--resume", "hermes-id"]);

    let cursor = CursorCliAdapter::with_root("missing");
    assert!(
        cursor
            .launch_plan(&SessionRef::new(Provider::CursorCli, "cursor-id"), &target)
            .is_err()
    );
    let in_place_target = LaunchTarget {
        fork: false,
        ..LaunchTarget::default()
    };
    let cursor_plan = cursor
        .launch_plan(
            &SessionRef::new(Provider::CursorCli, "cursor-id"),
            &in_place_target,
        )
        .expect("Cursor launch plan");
    assert_eq!(cursor_plan.args, ["--resume", "cursor-id"]);

    let opencode_plan = OpenCodeAdapter::default()
        .launch_plan(
            &SessionRef::new(Provider::OpenCode, "ses_fixture"),
            &in_place_target,
        )
        .expect("OpenCode launch plan");
    assert_eq!(opencode_plan.args, ["--session", "ses_fixture"]);
}

#[test]
fn registry_selects_all_local_provider_adapters() {
    let registry = AdapterRegistry::with_local_adapters();
    for provider in [
        Provider::Claude,
        Provider::Codex,
        Provider::OpenCode,
        Provider::Grok,
        Provider::Hermes,
        Provider::CursorCli,
        Provider::CursorIde,
    ] {
        assert_eq!(
            registry
                .adapter(provider)
                .expect("registered adapter")
                .provider(),
            provider
        );
    }
}

#[test]
fn grok_discovery_uses_read_only_search_catalog() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("session_search.sqlite");
    let connection = rusqlite::Connection::open(&database).expect("Grok search database");
    let _: String = connection
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .expect("WAL mode");
    connection
        .execute_batch(
            "CREATE TABLE session_docs (
                session_id TEXT PRIMARY KEY,
                cwd TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                title TEXT
            );",
        )
        .expect("Grok search schema");
    connection
        .execute(
            "INSERT INTO session_docs (session_id, cwd, updated_at, title)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                "77777777-7777-4777-8777-777777777777",
                "/workspace/demo",
                1_785_000_000_i64,
                "Catalog fixture"
            ],
        )
        .expect("Grok search fixture");
    let before = directory_contents(temporary.path());

    let adapter = GrokAdapter::with_root(temporary.path());
    let sessions = adapter
        .list_sessions(Some(Path::new("/workspace/demo")))
        .expect("Grok catalog discovery");

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].title.as_deref(), Some("Catalog fixture"));
    assert_eq!(sessions[0].event_count, 0);
    assert_eq!(directory_contents(temporary.path()), before);
    drop(connection);
}

#[test]
fn grok_catalog_session_reopens_by_exact_id() {
    let temporary = TempDir::new().expect("temporary directory");
    let id = "77777777-7777-4777-8777-777777777777";
    let session = temporary.path().join("workspace-hash").join(id);
    fs::create_dir_all(&session).expect("Grok session directory");
    fs::write(
        session.join("summary.json"),
        serde_json::json!({"id": id, "cwd": "/workspace/demo"}).to_string(),
    )
    .expect("Grok summary");
    fs::write(
        session.join("updates.jsonl"),
        serde_json::json!({
            "params": {"update": {"sessionUpdate": "user_message", "content": "hello"}}
        })
        .to_string(),
    )
    .expect("Grok updates");

    let adapter = GrokAdapter::with_root(temporary.path());
    let snapshot = adapter
        .read_session(&SessionRef::new(Provider::Grok, id))
        .expect("Grok exact read");

    assert_eq!(snapshot.events.len(), 1);
    assert_eq!(snapshot.events[0].kind, EventKind::MessageUser);
}

fn directory_contents(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = fs::read_dir(root)
        .expect("fixture directory")
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            Some((
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).ok()?,
            ))
        })
        .collect::<Vec<_>>();
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files
}
