use std::{path::PathBuf, time::Duration};

use acp::{
    testing::{spawn_fake_agent, FakeAgentHandle},
    AgentCapabilities, ContentBlock, CreateTerminalParams, InitializeResult, NewSessionResult,
    PermissionOption, PermissionOutcome, PermissionToolCall, PromptCapabilities, PromptResult,
    ReadTextFileParams, ReadTextFileResult, RequestPermissionParams, SessionMode, SessionModeState,
    SessionUpdate, StopReason, TerminalIdParams, TerminalOutputResult, ToolCallLocation,
    ToolCallStatus, WaitForTerminalExitResult, WriteTextFileParams, PROTOCOL_VERSION,
};
use editor_core::Selection;
use view::{
    acp::{AcpAttachOptions, AgentStatus, PermissionPrompt, TranscriptItem},
    current, current_ref,
    editor::{Action, EditorEvent},
};

use super::Fixture;

async fn pump_until(
    f: &mut Fixture,
    permissions: &mut Vec<PermissionPrompt>,
    mut cond: impl FnMut(&Fixture, &[PermissionPrompt]) -> bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !cond(f, permissions) {
            while let Ok(cb) = f.callbacks.try_recv() {
                cb(&mut f.editor);
            }
            if cond(f, permissions) {
                break;
            }
            tokio::select! {
                Some(cb) = f.callbacks.recv() => {
                    cb(&mut f.editor);
                }
                event = f.editor.wait_event() => {
                    match event {
                        EditorEvent::AcpEvent((id, ev)) => {
                            f.editor.handle_acp_event(id, ev).await;
                        }
                        EditorEvent::DocumentSaved(res) => {
                            if let Ok(ev) = res {
                                f.editor.complete_document_write(&ev);
                            }
                        }
                        EditorEvent::AcpPermission(prompt) => {
                            permissions.push(prompt);
                        }
                        _ => {}
                    }
                }
            }
        }
    })
    .await?;
    Ok(())
}

async fn attach_and_init(
    f: &mut Fixture,
) -> anyhow::Result<(acp::AgentId, FakeAgentHandle, Vec<PermissionPrompt>)> {
    let ws = stdx::path::normalize(f.dir.path().canonicalize()?);
    let mut handle_slot = None;
    let id = f.editor.attach_acp_client(
        "fake-agent".into(),
        ws,
        AcpAttachOptions::default(),
        |agent_id| {
            let (client, events, handle) = spawn_fake_agent(agent_id);
            handle_slot = Some(handle);
            (client, events)
        },
    );
    let mut agent = handle_slot.unwrap();

    let init_req = tokio::time::timeout(Duration::from_secs(5), agent.requests.recv())
        .await?
        .unwrap();
    assert_eq!(init_req.method, acp::methods::INITIALIZE);
    agent.reply_ok(
        init_req.id,
        &InitializeResult {
            protocol_version: PROTOCOL_VERSION,
            agent_capabilities: AgentCapabilities {
                load_session: true,
                prompt_capabilities: PromptCapabilities::default(),
                mcp_capabilities: None,
            },
            auth_methods: Vec::new(),
            agent_info: None,
        },
    );

    let new_req = tokio::time::timeout(Duration::from_secs(5), agent.requests.recv())
        .await?
        .unwrap();
    assert_eq!(new_req.method, acp::methods::SESSION_NEW);
    agent.reply_ok(
        new_req.id,
        &NewSessionResult {
            session_id: "sess-1".into(),
            modes: Some(SessionModeState {
                current_mode_id: "default".into(),
                available_modes: vec![
                    SessionMode {
                        id: "default".into(),
                        name: "Default".into(),
                        description: None,
                    },
                    SessionMode {
                        id: "plan".into(),
                        name: "Plan".into(),
                        description: None,
                    },
                ],
            }),
            models: None,
            config_options: Vec::new(),
        },
    );

    let mut permissions = Vec::new();
    pump_until(f, &mut permissions, |f, _| {
        f.editor
            .acp_session(id)
            .is_some_and(|s| s.status == AgentStatus::Ready)
    })
    .await?;

    Ok((id, agent, permissions))
}

#[tokio::test(flavor = "multi_thread")]
async fn handshake_prompt_and_streaming_transcript() -> anyhow::Result<()> {
    let mut f = Fixture::new("hello\n")?;
    let (id, mut agent, mut permissions) = attach_and_init(&mut f).await?;

    f.editor.acp_send_prompt(id, "Explain this file")?;
    let prompt_req = tokio::time::timeout(Duration::from_secs(5), agent.requests.recv())
        .await?
        .unwrap();
    assert_eq!(prompt_req.method, acp::methods::SESSION_PROMPT);

    agent.send_session_update(
        "sess-1",
        SessionUpdate::AgentThoughtChunk {
            content: ContentBlock::Text {
                text: "Reading ".into(),
            },
        },
    );
    agent.send_session_update(
        "sess-1",
        SessionUpdate::AgentThoughtChunk {
            content: ContentBlock::Text {
                text: "file".into(),
            },
        },
    );
    agent.send_session_update(
        "sess-1",
        SessionUpdate::ToolCall {
            tool_call_id: "tc-1".into(),
            title: "Inspecting".into(),
            kind: Some("read".into()),
            status: Some(ToolCallStatus::InProgress),
            locations: vec![ToolCallLocation {
                path: PathBuf::from("/tmp/a.rs"),
                line: Some(1),
            }],
            raw_input: None,
            content: Vec::new(),
        },
    );
    agent.send_session_update(
        "sess-1",
        SessionUpdate::ToolCallUpdate {
            tool_call_id: "tc-1".into(),
            title: None,
            kind: None,
            status: Some(ToolCallStatus::Completed),
            locations: None,
            raw_output: None,
            content: None,
        },
    );
    agent.send_session_update(
        "sess-1",
        SessionUpdate::AgentMessageChunk {
            content: ContentBlock::Text {
                text: "Done.".into(),
            },
        },
    );
    agent.send_session_update(
        "sess-1",
        SessionUpdate::CurrentModeUpdate {
            current_mode_id: "plan".into(),
        },
    );
    agent.reply_ok(
        prompt_req.id,
        &PromptResult {
            stop_reason: StopReason::EndTurn,
        },
    );

    pump_until(&mut f, &mut permissions, |f, _| {
        f.editor.acp_session(id).is_some_and(|s| {
            s.status == AgentStatus::Ready
                && s.last_stop_reason == Some(StopReason::EndTurn)
                && s.modes
                    .as_ref()
                    .is_some_and(|m| m.current_mode_id == "plan")
        })
    })
    .await?;

    let session = f.editor.acp_session(id).unwrap();
    assert_eq!(
        session.modes.as_ref().unwrap().current_mode_id,
        "plan"
    );
    assert_eq!(
        session.transcript,
        vec![
            TranscriptItem::UserPrompt("Explain this file".into()),
            TranscriptItem::AgentThought("Reading file".into()),
            TranscriptItem::ToolCall {
                id: "tc-1".into(),
                title: "Inspecting".into(),
                kind: Some("read".into()),
                status: Some(ToolCallStatus::Completed),
                locations: vec![ToolCallLocation {
                    path: PathBuf::from("/tmp/a.rs"),
                    line: Some(1),
                }],
            },
            TranscriptItem::AgentMessage("Done.".into()),
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_read_text_file_serves_unsaved_buffer_and_line_slices() -> anyhow::Result<()> {
    let mut f = Fixture::new("disk-line-1\ndisk-line-2\ndisk-line-3\n")?;
    let doc_path = current_ref!(f.editor).1.path().unwrap().to_owned();
    f.replace("unsaved-1\nunsaved-2\nunsaved-3\nunsaved-4\n");

    let closed_path = f.dir.path().canonicalize()?.join("closed.txt");
    std::fs::write(&closed_path, "closed-a\nclosed-b\n")?;

    let (id, agent, mut permissions) = attach_and_init(&mut f).await?;

    let read_open = tokio::spawn(agent.send_request(
        acp::methods::FS_READ_TEXT_FILE,
        &ReadTextFileParams {
            session_id: "sess-1".into(),
            path: doc_path.clone(),
            line: Some(2),
            limit: Some(2),
        },
    ));
    tokio::pin!(read_open);
    let mut open_resp = None;
    pump_until(&mut f, &mut permissions, |_, _| {
        use futures_util::FutureExt;
        if open_resp.is_none()
            && let Some(res) = read_open.as_mut().now_or_never()
        {
            open_resp = Some(res.unwrap().unwrap());
        }
        open_resp.is_some()
    })
    .await?;
    let open_result: ReadTextFileResult =
        serde_json::from_value(open_resp.unwrap().result.unwrap())?;
    assert_eq!(open_result.content, "unsaved-2\nunsaved-3\n");

    let read_closed = tokio::spawn(agent.send_request(
        acp::methods::FS_READ_TEXT_FILE,
        &ReadTextFileParams {
            session_id: "sess-1".into(),
            path: closed_path,
            line: None,
            limit: None,
        },
    ));
    tokio::pin!(read_closed);
    let mut closed_resp = None;
    pump_until(&mut f, &mut permissions, |_, _| {
        use futures_util::FutureExt;
        if closed_resp.is_none()
            && let Some(res) = read_closed.as_mut().now_or_never()
        {
            closed_resp = Some(res.unwrap().unwrap());
        }
        closed_resp.is_some()
    })
    .await?;
    let closed_result: ReadTextFileResult =
        serde_json::from_value(closed_resp.unwrap().result.unwrap())?;
    assert_eq!(closed_result.content, "closed-a\nclosed-b\n");

    let outside = tokio::spawn(agent.send_request(
        acp::methods::FS_READ_TEXT_FILE,
        &ReadTextFileParams {
            session_id: "sess-1".into(),
            path: PathBuf::from("/etc/passwd"),
            line: None,
            limit: None,
        },
    ));
    tokio::pin!(outside);
    let mut outside_resp = None;
    pump_until(&mut f, &mut permissions, |_, _| {
        use futures_util::FutureExt;
        if outside_resp.is_none()
            && let Some(res) = outside.as_mut().now_or_never()
        {
            outside_resp = Some(res.unwrap().unwrap());
        }
        outside_resp.is_some()
    })
    .await?;
    assert!(outside_resp.unwrap().error.is_some());
    assert!(f.editor.acp_session(id).is_some());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_write_text_file_updates_buffer_autosaves_and_drives_ai_review_hunks() -> anyhow::Result<()>
{
    let mut f = Fixture::new("a\nb\nc\nd\ne\nf\ng\nh\ni\n")?;
    f.configure(|cfg| {
        cfg.files.reload.enable = true;
        cfg.files.reload.prompt_if_modified = true;
        cfg.acp.auto_save_ai_writes = true;
    });
    let doc_id = current_ref!(f.editor).1.id();
    let doc_path = current_ref!(f.editor).1.path().unwrap().to_owned();
    // Unsaved human edit before AI writes (`ApplyToBuffer` keeps this as AI baseline).
    f.replace("a\nb\nc\nd\ne\nf\ng\nh\ni_human\n");

    let (_id, agent, mut permissions) = attach_and_init(&mut f).await?;

    let ai_content = "a\nAI1\nc\nd\ne\nf\ng\nAI2\ni_human\n";
    let write_req = tokio::spawn({
        let path = doc_path.clone();
        async move {
            agent
                .send_request(
                    acp::methods::FS_WRITE_TEXT_FILE,
                    &WriteTextFileParams {
                        session_id: "sess-1".into(),
                        path,
                        content: ai_content.into(),
                    },
                )
                .await
        }
    });
    tokio::pin!(write_req);
    let mut write_resp = None;
    pump_until(&mut f, &mut permissions, |f, _| {
        use futures_util::FutureExt;
        if write_resp.is_none()
            && let Some(res) = write_req.as_mut().now_or_never()
        {
            write_resp = Some(res.unwrap().unwrap());
        }
        write_resp.is_some() && !f.editor.has_pending_writes()
    })
    .await?;
    assert!(write_resp.unwrap().error.is_none());

    // Live buffer and disk both reflect the AI write, with no reload prompt queued.
    assert_eq!(f.editor.document(doc_id).unwrap().text(), ai_content);
    assert_eq!(std::fs::read_to_string(&doc_path)?, ai_content);
    assert!(!f.editor.document(doc_id).unwrap().is_modified());
    assert!(view::features::auto_reload::next_reload_request(&mut f.editor).is_none());

    let files = f.editor.ai_review_files();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].hunk_count, 2);

    // Open a native ReviewDocument for the AI changes.
    let review_id = f.editor.open_ai_review(&doc_path, Action::VerticalSplit)?;
    pump_until(&mut f, &mut permissions, |f, _| {
        f.editor
            .document(review_id)
            .and_then(|d| d.review())
            .is_some_and(|r| !r.is_loading())
    })
    .await?;
    let review_text = f.editor.document(review_id).unwrap().text().to_string();
    assert!(review_text.contains("AI1"));
    assert!(review_text.contains("AI2"));

    // Reject hunk 0 ("AI1" -> "b"), then accept hunk 0 ("AI2").
    f.editor.reject_ai_hunk(&doc_path, 0)?;
    assert_eq!(
        f.editor.document(doc_id).unwrap().text(),
        "a\nb\nc\nd\ne\nf\ng\nAI2\ni_human\n"
    );
    assert_eq!(f.editor.ai_review_files()[0].hunk_count, 1);

    let cleared = f.editor.accept_ai_hunk(&doc_path, 0)?;
    assert!(cleared);
    assert!(f.editor.ai_review_files().is_empty());
    pump_until(&mut f, &mut permissions, |f, _| !f.editor.has_pending_writes()).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn disjoint_human_edit_rebases_baseline_during_pending_ai_review() -> anyhow::Result<()> {
    let mut f = Fixture::new("top\nold\nbottom\n")?;
    let doc_id = current_ref!(f.editor).1.id();
    let doc_path = current_ref!(f.editor).1.path().unwrap().to_owned();
    let (_id, agent, mut permissions) = attach_and_init(&mut f).await?;

    let write_req = tokio::spawn({
        let path = doc_path.clone();
        async move {
            agent
                .send_request(
                    acp::methods::FS_WRITE_TEXT_FILE,
                    &WriteTextFileParams {
                        session_id: "sess-1".into(),
                        path,
                        content: "top\nai\nbottom\n".into(),
                    },
                )
                .await
        }
    });
    tokio::pin!(write_req);
    let mut done = false;
    pump_until(&mut f, &mut permissions, |f, _| {
        use futures_util::FutureExt;
        if !done && write_req.as_mut().now_or_never().is_some() {
            done = true;
        }
        done && !f.editor.has_pending_writes()
    })
    .await?;

    // Human edits line 0 ("top" -> "human_top"), disjoint from AI hunk at line 1.
    let (view, doc) = current!(f.editor);
    assert_eq!(doc.id(), doc_id);
    doc.set_selection(view.id, Selection::single(0, 3));
    view::editing::replace_selections(doc, view.id, "human_top").unwrap();

    let files = f.editor.ai_review_files();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].hunk_count, 1);
    assert!(!files[0].overlap_with_human);

    // Rejecting the single AI hunk must keep the human's "human_top" edit intact.
    f.editor.reject_ai_hunk(&doc_path, 0)?;
    assert_eq!(
        f.editor.document(doc_id).unwrap().text(),
        "human_top\nold\nbottom\n"
    );
    assert!(f.editor.ai_review_files().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_prompt_delivers_via_inbox_and_cancels_on_stop() -> anyhow::Result<()> {
    let mut f = Fixture::new("x\n")?;
    let (id, agent, mut permissions) = attach_and_init(&mut f).await?;

    let perm1 = tokio::spawn(agent.send_request(
        acp::methods::SESSION_REQUEST_PERMISSION,
        &RequestPermissionParams {
            session_id: "sess-1".into(),
            tool_call: PermissionToolCall {
                tool_call_id: "tc-perm-1".into(),
                title: Some("Run command".into()),
                kind: Some("execute".into()),
                status: None,
                locations: Vec::new(),
                raw_input: None,
            },
            options: vec![PermissionOption {
                option_id: "allow".into(),
                name: "Allow".into(),
                kind: "allow_once".into(),
            }],
        },
    ));
    pump_until(&mut f, &mut permissions, |_, perms| perms.len() == 1).await?;

    let prompt = permissions.pop().unwrap();
    f.editor.resolve_acp_permission(
        prompt.id,
        PermissionOutcome::Selected {
            option_id: "allow".into(),
        },
    )?;

    let resp1 = perm1.await?;
    let res1: acp::RequestPermissionResult =
        serde_json::from_value(resp1?.result.unwrap())?;
    assert_eq!(
        res1.outcome,
        PermissionOutcome::Selected {
            option_id: "allow".into(),
        }
    );

    // Second permission request cancelled automatically when agent stops.
    let perm2 = tokio::spawn(agent.send_request(
        acp::methods::SESSION_REQUEST_PERMISSION,
        &RequestPermissionParams {
            session_id: "sess-1".into(),
            tool_call: PermissionToolCall {
                tool_call_id: "tc-perm-2".into(),
                title: Some("Delete file".into()),
                kind: Some("delete".into()),
                status: None,
                locations: Vec::new(),
                raw_input: None,
            },
            options: Vec::new(),
        },
    ));
    pump_until(&mut f, &mut permissions, |_, perms| perms.len() == 1).await?;
    assert!(f.editor.stop_acp_agent(id));

    let resp2 = perm2.await??;
    let res2: acp::RequestPermissionResult =
        serde_json::from_value(resp2.result.unwrap())?;
    assert_eq!(res2.outcome, PermissionOutcome::Cancelled);
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn managed_terminal_create_output_wait_and_release() -> anyhow::Result<()> {
    let mut f = Fixture::new("x\n")?;
    let (_id, agent, mut permissions) = attach_and_init(&mut f).await?;

    let runner = tokio::spawn(async move {
        let created = agent
            .send_request(
                acp::methods::TERMINAL_CREATE,
                &CreateTerminalParams {
                    session_id: "sess-1".into(),
                    command: "sh".into(),
                    args: vec!["-c".into(), "printf 'hello-acp'".into()],
                    cwd: None,
                    env: Vec::new(),
                    output_byte_limit: None,
                },
            )
            .await?;
        let created: acp::CreateTerminalResult =
            serde_json::from_value(created.result.unwrap())?;

        let exit = agent
            .send_request(
                acp::methods::TERMINAL_WAIT_FOR_EXIT,
                &TerminalIdParams {
                    session_id: "sess-1".into(),
                    terminal_id: created.terminal_id.clone(),
                },
            )
            .await?;
        let exit: WaitForTerminalExitResult = serde_json::from_value(exit.result.unwrap())?;

        let out = agent
            .send_request(
                acp::methods::TERMINAL_OUTPUT,
                &TerminalIdParams {
                    session_id: "sess-1".into(),
                    terminal_id: created.terminal_id.clone(),
                },
            )
            .await?;
        let out: TerminalOutputResult = serde_json::from_value(out.result.unwrap())?;

        let rel = agent
            .send_request(
                acp::methods::TERMINAL_RELEASE,
                &TerminalIdParams {
                    session_id: "sess-1".into(),
                    terminal_id: created.terminal_id,
                },
            )
            .await?;
        assert!(rel.error.is_none());
        anyhow::Ok((exit, out))
    });

    tokio::pin!(runner);
    let mut finished = None;
    pump_until(&mut f, &mut permissions, |_, _| {
        use futures_util::FutureExt;
        if finished.is_none()
            && let Some(res) = runner.as_mut().now_or_never()
        {
            finished = Some(res.unwrap().unwrap());
        }
        finished.is_some()
    })
    .await?;

    let (exit, out) = finished.unwrap();
    assert_eq!(exit.exit_code, Some(0));
    assert_eq!(out.output, "hello-acp");
    assert!(!out.truncated);
    Ok(())
}

#[cfg(feature = "git")]
#[tokio::test(flavor = "multi_thread")]
async fn dirty_delta_vcs_snapshot_captures_out_of_band_shell_edits() -> anyhow::Result<()> {
    let mut f = Fixture::new("clean\n")?;
    let ws = stdx::path::normalize(f.dir.path().canonicalize()?);
    let file_a = ws.join("a.txt");
    let file_b = ws.join("b.txt");
    std::fs::write(&file_a, "base-a\n")?;
    std::fs::write(&file_b, "base-b\n")?;

    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&ws)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["add", "a.txt", "b.txt"]);
    git(&["commit", "-m", "initial"]);

    // Pre-existing unstaged human edit to file A (not open in Editor).
    std::fs::write(&file_a, "human-unstaged-a\n")?;

    let (id, mut agent, mut permissions) = attach_and_init(&mut f).await?;
    f.editor.acp_send_prompt(id, "Run sed")?;
    let prompt_req = tokio::time::timeout(Duration::from_secs(5), agent.requests.recv())
        .await?
        .unwrap();

    // Simulate out-of-band shell edits (`sed -i`) to both pre-dirty file A and clean file B.
    std::fs::write(&file_a, "human-unstaged-a\nsed-added-a\n")?;
    std::fs::write(&file_b, "sed-edited-b\n")?;

    agent.reply_ok(
        prompt_req.id,
        &PromptResult {
            stop_reason: StopReason::EndTurn,
        },
    );

    pump_until(&mut f, &mut permissions, |f, _| {
        f.editor
            .acp_session(id)
            .is_some_and(|s| s.status == AgentStatus::Ready)
            && f.editor.ai_review_files().len() == 2
    })
    .await?;

    let files = f.editor.ai_review_files();
    assert_eq!(files.len(), 2);

    // Rejecting file A must restore the human's pre-turn unstaged edit, NOT HEAD!
    f.editor.reject_ai_file(&file_a)?;
    assert_eq!(std::fs::read_to_string(&file_a)?, "human-unstaged-a\n");

    // Rejecting file B must restore HEAD ("base-b\n").
    f.editor.reject_ai_file(&file_b)?;
    assert_eq!(std::fs::read_to_string(&file_b)?, "base-b\n");
    assert!(f.editor.ai_review_files().is_empty());
    Ok(())
}
