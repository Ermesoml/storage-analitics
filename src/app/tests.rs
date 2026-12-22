use ratatui::backend::TestBackend;
use serde_json::json;

use super::*;

#[cfg(unix)]
mod unix {
    use crate::app::*;
    use std::os::unix::{ffi::OsStringExt, fs::symlink};

    fn scan(path: &Path, conn: Option<&Connection>) -> DirectoryScanResult {
        let (sender, _) = mpsc::channel();
        let generation = Arc::new(AtomicU64::new(1));
        scan_directory_recursive(
            path,
            path,
            false,
            1,
            &generation,
            &sender,
            &mut DirectoryProgress::new(),
            conn,
            &ScanPolicy::new(path).unwrap(),
            true,
        )
    }

    #[test]
    fn totals_nested_files_without_following_directory_or_file_symlinks() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("small"), [0; 7]).unwrap();
        fs::write(root.join("nested/large"), [0; 31]).unwrap();
        fs::write(fixture.path().join("outside"), [0; 100]).unwrap();
        symlink(&root, root.join("loop")).unwrap();
        symlink(fixture.path().join("outside"), root.join("external-link")).unwrap();
        let result = scan(&root, None);
        assert_eq!(result.size_bytes, 38);
        assert_eq!(result.error_count, 0);
        let link = fs::read_dir(&root)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.file_name() == "loop")
            .unwrap();
        assert_eq!(
            build_entry(&link, None, &ScanPolicy::new(&root).unwrap(), true)
                .unwrap()
                .kind,
            EntryKind::Link
        );
    }

    #[test]
    fn cache_keeps_case_sensitive_directories_separate() {
        let fixture = tempfile::tempdir().unwrap();
        let cache = CacheStore::new(fixture.path()).unwrap();
        let conn = cache.open_connection().unwrap();
        let upper = fixture.path().join("Documents");
        let lower = fixture.path().join("documents");
        fs::create_dir(&upper).unwrap();
        if let Err(error) = fs::create_dir(&lower) {
            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            return;
        }
        fs::write(upper.join("file"), [0; 9]).unwrap();
        fs::write(lower.join("file"), [0; 21]).unwrap();
        assert_eq!(scan(&upper, Some(&conn)).size_bytes, 9);
        assert_eq!(scan(&lower, Some(&conn)).size_bytes, 21);
        assert_eq!(
            load_cached_directory(&conn, &upper)
                .unwrap()
                .unwrap()
                .recursive_size,
            9
        );
        assert_eq!(
            load_cached_directory(&conn, &lower)
                .unwrap()
                .unwrap()
                .recursive_size,
            21
        );
    }

    #[test]
    fn cache_keys_preserve_non_utf8_paths() {
        let first = PathBuf::from(OsString::from_vec(b"/tmp/\xff".to_vec()));
        let second = PathBuf::from(OsString::from_vec(b"/tmp/\xfe".to_vec()));
        assert_ne!(normalize_path_key(&first), normalize_path_key(&second));
    }

    #[test]
    fn cache_keys_preserve_case() {
        assert_ne!(
            normalize_path_key(Path::new("/tmp/Documents")),
            normalize_path_key(Path::new("/tmp/documents"))
        );
    }

    #[test]
    fn changed_file_metadata_invalidates_the_directory_cache() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), [0; 7]).unwrap();
        let cache = CacheStore::new(fixture.path()).unwrap();
        let conn = cache.open_connection().unwrap();
        assert_eq!(scan(&root, Some(&conn)).size_bytes, 7);
        fs::write(root.join("file"), [0; 42]).unwrap();
        assert_eq!(scan(&root, Some(&conn)).size_bytes, 42);
    }

    #[test]
    fn terminal_control_characters_are_escaped() {
        assert_eq!(
            platform::display_text("folder\x1b[31m\n"),
            "folder\\u{1b}[31m\\n"
        );
    }

    #[test]
    fn mount_boundaries_are_excluded_from_initial_tasks_and_recursive_totals() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        let virtual_mount = root.join("proc");
        let bind_mount = root.join("nested/bind");
        fs::create_dir_all(&virtual_mount).unwrap();
        fs::create_dir_all(&bind_mount).unwrap();
        fs::write(virtual_mount.join("synthetic"), [0; 900]).unwrap();
        fs::write(bind_mount.join("duplicate"), [0; 700]).unwrap();
        fs::write(root.join("nested/local"), [0; 31]).unwrap();
        fs::write(root.join("direct"), [0; 7]).unwrap();
        let policy = ScanPolicy::from_mounts(std::collections::BTreeMap::from([
            (virtual_mount.clone(), true),
            (bind_mount.clone(), false),
        ]));
        let entry = fs::read_dir(&root)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.file_name() == "proc")
            .unwrap();
        let initial = build_entry(&entry, None, &policy, true).unwrap();
        assert_eq!(initial.kind, EntryKind::Virtual);
        assert_eq!(initial.size_state, SizeState::Complete);
        assert!(!initial.kind.can_enter());

        let cache = CacheStore::new(fixture.path()).unwrap();
        let conn = cache.open_connection().unwrap();
        assert_eq!(scan(&root, Some(&conn)).size_bytes, 1638);
        let (sender, _) = mpsc::channel();
        let result = scan_directory_recursive(
            &root,
            &root,
            false,
            1,
            &Arc::new(AtomicU64::new(1)),
            &sender,
            &mut DirectoryProgress::new(),
            Some(&conn),
            &policy,
            true,
        );
        assert_eq!(result.size_bytes, 38);
        assert_eq!(result.error_count, 0);
        assert!(policy.check_deletion(&virtual_mount).is_err());
        assert!(policy.check_deletion(&root).is_err());
        assert!(policy.check_deletion(&root.join("direct")).is_ok());
        #[cfg(target_os = "linux")]
        assert!(ScanPolicy::new(Path::new("/proc")).is_err());
        #[cfg(target_os = "macos")]
        assert!(ScanPolicy::new(Path::new("/dev")).is_err());
    }
}

fn scan_tree(path: &Path, conn: Option<&Connection>) -> DirectoryScanResult {
    let (sender, _) = mpsc::channel();
    let generation = Arc::new(AtomicU64::new(1));
    scan_directory_recursive(
        path,
        path,
        false,
        1,
        &generation,
        &sender,
        &mut DirectoryProgress::new(),
        conn,
        &ScanPolicy::new(path).unwrap(),
        true,
    )
}

#[test]
fn deep_file_changes_invalidate_ancestor_cache() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("root");
    let nested = root.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("file"), [0; 7]).unwrap();
    let cache = CacheStore::new(fixture.path()).unwrap();
    let conn = cache.open_connection().unwrap();

    assert_eq!(scan_tree(&root, Some(&conn)).size_bytes, 7);
    fs::write(nested.join("file"), [0; 42]).unwrap();
    assert_eq!(scan_tree(&root, Some(&conn)).size_bytes, 42);
}

#[test]
fn deletes_cache_subtree() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("root");
    let child = root.join("child");
    let sibling = fixture.path().join("sibling");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    let cache = CacheStore::new(fixture.path()).unwrap();
    let conn = cache.open_connection().unwrap();

    save_cached_directory(&conn, &root, "root", 1).unwrap();
    save_cached_directory(&conn, &child, "child", 2).unwrap();
    save_cached_directory(&conn, &sibling, "sibling", 3).unwrap();

    assert_eq!(cache.delete_subtree(&root).unwrap(), 2);
    assert!(load_cached_directory(&conn, &root).unwrap().is_none());
    assert!(load_cached_directory(&conn, &child).unwrap().is_none());
    assert!(load_cached_directory(&conn, &sibling).unwrap().is_some());
}

fn test_app() -> App {
    let (scanner_tx, scanner_rx) = mpsc::channel();
    let (deletion_tx, deletion_rx) = mpsc::channel();
    let (chat_tx, chat_rx) = mpsc::channel();
    let empty = Rect {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    };

    let mut chat = ChatState::new();
    chat.phase = ChatPhase::Ready;
    chat.stream_connected = true;
    chat.selected_model = Some(default_model_choice());
    chat.push_notice("Connected to OpenCode test.");
    chat.push_user_echo("What is using space?".to_string());
    chat.push_notice("The largest entry is big-folder.");

    App {
        view: View::Directory,
        drives: Vec::new(),
        drives_state: TableState::default(),
        entries: vec![
            EntryInfo {
                path: PathBuf::from("D:\\test\\big-folder"),
                name: "big-folder".to_string(),
                kind: EntryKind::Directory,
                size_bytes: 123_456_789,
                size_state: SizeState::Complete,
            },
            EntryInfo {
                path: PathBuf::from("D:\\test\\file.bin"),
                name: "file.bin".to_string(),
                kind: EntryKind::File,
                size_bytes: 42_000,
                size_state: SizeState::Complete,
            },
        ],
        entries_state: select_first(TableState::default(), 2),
        current_root: Some(PathBuf::from("D:\\")),
        current_path: Some(PathBuf::from("D:\\test")),
        scan_progress: ScanProgress {
            request_id: 1,
            total_entries: 2,
            resolved_entries: 2,
            error_count: 0,
            started: true,
            scanning: false,
        },
        scanner_tx,
        scanner_rx,
        scan_generation: Arc::new(AtomicU64::new(1)),
        cache_store: CacheStore {
            db_path: Arc::new(PathBuf::from("test-cache.sqlite3")),
        },
        status: "Finished scanning.".to_string(),
        spinner_index: 0,
        last_content_height: 10,
        user_moved_selection: false,
        pending_delete: None,
        pending_open: None,
        is_deleting: false,
        deletion_tx,
        deletion_rx,
        focus: Focus::Chat,
        chat,
        chat_tx,
        chat_rx,
        chat_init_in_flight: false,
        explorer_area: empty,
        chat_area: empty,
        chat_transcript_area: empty,
        chat_input_area: empty,
    }
}

#[test]
fn formats_small_bytes() {
    assert_eq!(human_bytes(999), "999 B");
    assert_eq!(human_bytes(1024), "1.00 KB");
}

#[test]
fn formats_large_bytes() {
    assert_eq!(human_bytes(10 * 1024 * 1024), "10.0 MB");
    assert_eq!(human_bytes(250 * 1024 * 1024 * 1024), "250 GB");
}
fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[test]
fn draws_chat_layout_in_all_states() {
    let mut app = test_app();
    let backend = TestBackend::new(120, 40);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal.draw(|frame| app.draw(frame)).unwrap();
    let text = buffer_text(&terminal);
    assert!(text.contains("AI Chat"));
    assert!(text.contains("What is using space?"));
    assert!(text.contains("Message"));
    assert!(text.contains("opencode-go/deepseek-v4.1-flash"));

    app.chat.yolo = true;
    terminal.draw(|frame| app.draw(frame)).unwrap();
    assert!(buffer_text(&terminal).contains("YOLO"));
    app.chat.yolo = false;

    app.focus = Focus::Explorer;
    terminal.draw(|frame| app.draw(frame)).unwrap();

    app.chat.models = vec![default_model_choice()];
    app.chat.model_picker = Some(ModelPicker {
        filter: "deep".to_string(),
        selected: 0,
    });
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let text = buffer_text(&terminal);
    assert!(text.contains("Select Model"));
    assert!(text.contains("Filter: deep"));

    app.chat.model_picker = None;
    app.chat.permission = Some(PermissionPrompt {
        id: "per_1".to_string(),
        permission: "bash".to_string(),
        patterns: vec!["rm -rf".to_string()],
    });
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let text = buffer_text(&terminal);
    assert!(text.contains("Permission Required"));
    assert!(text.contains("bash"));
}

#[test]
fn confirms_before_opening_files() {
    let mut app = test_app();
    app.focus = Focus::Explorer;
    app.entries_state.select(Some(1));
    app.open_selected();
    assert_eq!(app.pending_open, Some(PathBuf::from("D:\\test\\file.bin")));

    let backend = TestBackend::new(120, 40);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let text = buffer_text(&terminal);
    assert!(text.contains("Confirm Open"));
    assert!(text.contains("Are you sure you want to open this file?"));
    assert!(text.contains("file.bin"));
    assert!(text.contains("Enter to open | Esc to cancel"));

    let handled = app
        .handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ))
        .unwrap();
    assert!(handled);
    assert!(app.pending_open.is_none());
    assert_eq!(app.status, "Open cancelled.");
}

#[test]
fn toggles_yolo_mode() {
    let mut app = test_app();
    assert!(!app.chat.yolo);

    app.toggle_yolo_mode();
    assert!(app.chat.yolo);
    assert!(app.chat.messages.iter().any(|message| {
        message
            .parts
            .iter()
            .any(|part| part.text.contains("YOLO mode on"))
    }));

    app.toggle_yolo_mode();
    assert!(!app.chat.yolo);
    assert!(app.chat.messages.iter().any(|message| {
        message
            .parts
            .iter()
            .any(|part| part.text.contains("YOLO mode off"))
    }));
}

#[test]
fn sanitizes_chat_control_characters() {
    assert_eq!(
        sanitize_chat_text("ok\nnext\ttab\x1b[31m"),
        "ok\nnext\ttab\\u{1b}[31m"
    );
}

#[test]
fn wraps_text_at_word_boundaries() {
    assert_eq!(wrap_text("hello world", 5), vec!["hello", "world"]);
    assert_eq!(wrap_text("abcdefgh", 4), vec!["abcd", "efgh"]);
    assert_eq!(wrap_text("", 4), vec![""]);
}

#[test]
fn splits_text_at_character_index() {
    assert_eq!(split_at_char("abc", 1), ("a".to_string(), "bc".to_string()));
    assert_eq!(
        split_at_char("ação", 2),
        ("aç".to_string(), "ão".to_string())
    );
}

#[test]
fn applies_streamed_text_deltas() {
    let mut chat = ChatState::new();
    chat.apply_text_started(
        &json!({"assistantMessageID": "msg_1", "ordinal": 0}),
        ChatPartKind::Text,
    );
    chat.apply_text_delta(
        &json!({"assistantMessageID": "msg_1", "ordinal": 0, "delta": "Hel"}),
        ChatPartKind::Text,
    );
    chat.apply_text_delta(
        &json!({"assistantMessageID": "msg_1", "ordinal": 0, "delta": "lo"}),
        ChatPartKind::Text,
    );

    assert_eq!(chat.messages[0].parts[0].text, "Hello");
}

#[test]
fn handles_v2_session_events_and_tools() {
    let mut app = test_app();
    app.chat.messages.clear();
    app.chat.busy = true;

    app.handle_bus_event(
        json!({"type": "session.execution.started", "data": {"sessionID": "ses_test"}}),
    );
    app.handle_bus_event(json!({
        "type": "session.step.started",
        "data": {"sessionID": "ses_test", "assistantMessageID": "msg_a"}
    }));
    app.handle_bus_event(json!({
        "type": "session.reasoning.started",
        "data": {"sessionID": "ses_test", "assistantMessageID": "msg_a", "ordinal": 0}
    }));
    app.handle_bus_event(json!({
        "type": "session.reasoning.delta",
        "data": {"sessionID": "ses_test", "assistantMessageID": "msg_a", "ordinal": 0, "delta": "think"}
    }));
    app.handle_bus_event(json!({
        "type": "session.tool.input.started",
        "data": {"sessionID": "ses_test", "assistantMessageID": "msg_a", "id": "call_1", "name": "read"}
    }));
    app.handle_bus_event(json!({
        "type": "session.tool.called",
        "data": {
            "sessionID": "ses_test",
            "assistantMessageID": "msg_a",
            "id": "call_1",
            "input": {"path": "/tmp/file"}
        }
    }));
    app.handle_bus_event(json!({
        "type": "session.tool.success",
        "data": {"sessionID": "ses_test", "assistantMessageID": "msg_a", "id": "call_1"}
    }));
    app.handle_bus_event(json!({
        "type": "session.text.started",
        "data": {"sessionID": "ses_test", "assistantMessageID": "msg_a", "ordinal": 0}
    }));
    app.handle_bus_event(json!({
        "type": "session.text.delta",
        "data": {"sessionID": "ses_test", "assistantMessageID": "msg_a", "ordinal": 0, "delta": "Hello"}
    }));
    app.handle_bus_event(json!({
        "type": "session.usage.updated",
        "data": {
            "sessionID": "ses_test",
            "cost": 0.01,
            "tokens": {"input": 10, "output": 2, "reasoning": 3, "cache": {"read": 0, "write": 0}}
        }
    }));
    app.handle_bus_event(
        json!({"type": "session.execution.succeeded", "data": {"sessionID": "ses_test"}}),
    );

    assert!(!app.chat.busy);
    assert_eq!(app.chat.status, "Ready.");
    assert_eq!(app.chat.session_cost, 0.01);
    assert_eq!(app.chat.session_tokens, 15);
    let message = app
        .chat
        .messages
        .iter()
        .find(|message| message.id == "msg_a")
        .unwrap();
    assert!(message.completed);
    assert_eq!(message.parts[0].kind, ChatPartKind::Reasoning);
    assert_eq!(message.parts[0].text, "think");
    let tool = message
        .parts
        .iter()
        .find(|part| part.kind == ChatPartKind::Tool)
        .and_then(|part| part.tool.as_ref())
        .unwrap();
    assert_eq!(tool.name, "read");
    assert_eq!(tool.status, "completed");
    assert_eq!(tool.title, "/tmp/file");
    let text = message
        .parts
        .iter()
        .find(|part| part.kind == ChatPartKind::Text)
        .unwrap();
    assert_eq!(text.text, "Hello");
}

#[test]
fn chat_context_includes_current_folder_and_selection() {
    let app = test_app();
    let context = app.chat_context();

    assert!(context.starts_with(CHAT_CONTEXT_MARKER));
    assert!(context.contains("Current folder: D:\\test"));
    assert!(context.contains("Selected item: [dir] big-folder"));
    assert!(context.contains("D:\\test\\big-folder"));
    assert!(context.contains("file.bin"));
}

#[test]
fn queues_permission_requests() {
    let mut chat = ChatState::new();
    chat.enqueue_permission(&json!({
        "id": "per_1",
        "sessionID": "ses_1",
        "action": "bash",
        "resources": ["rm -rf"]
    }));
    chat.enqueue_permission(&json!({
        "id": "per_2",
        "sessionID": "ses_1",
        "action": "edit",
        "resources": ["src/main.rs"]
    }));

    assert_eq!(chat.permission.as_ref().unwrap().id, "per_1");
    assert_eq!(chat.permission.as_ref().unwrap().permission, "bash");
    assert_eq!(chat.permission.as_ref().unwrap().patterns, ["rm -rf"]);
    chat.activate_next_permission();
    assert_eq!(chat.permission.as_ref().unwrap().id, "per_2");
}

#[test]
fn formats_v2_structured_errors() {
    assert_eq!(
        error_message(Some(&json!({
            "type": "ProviderAuthError",
            "message": "invalid credentials"
        }))),
        Some("ProviderAuthError: invalid credentials".to_string())
    );
    assert_eq!(
        error_message(Some(&json!("plain error"))),
        Some("plain error".to_string())
    );
}

#[test]
fn filters_models_by_provider_and_name() {
    let models = vec![
        ModelChoice {
            provider_id: "opencode-go".to_string(),
            provider_name: "OpenCode Go".to_string(),
            model_id: "deepseek-v4.1-flash".to_string(),
            model_name: "DeepSeek V4.1 Flash".to_string(),
        },
        ModelChoice {
            provider_id: "openai".to_string(),
            provider_name: "OpenAI".to_string(),
            model_id: "gpt-5.6".to_string(),
            model_name: "GPT 5.6".to_string(),
        },
    ];

    let chat = ChatState {
        models: models.clone(),
        ..ChatState::new()
    };

    assert_eq!(chat.filtered_model_indices("deepseek"), vec![0]);
    assert_eq!(chat.filtered_model_indices("openai"), vec![1]);
    assert_eq!(chat.filtered_model_indices("open"), vec![0, 1]);
}

#[test]
fn formats_token_counts() {
    assert_eq!(compact_tokens(999), "999");
    assert_eq!(compact_tokens(1_500), "1.5k");
    assert_eq!(compact_tokens(2_500_000), "2.5M");
}
