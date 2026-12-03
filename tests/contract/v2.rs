use super::*;

async fn session(server: &TestServer) -> String {
    server.post("/api/session",&json!({"title":"V2 test","location":{"directory":server.directory},"model":{"id":"test-model","providerID":"mock"},"permissions":[{"action":"*","resource":"*","effect":"allow"}]})).send().await.unwrap().error_for_status().unwrap().json::<Value>().await.unwrap()["data"]["id"].as_str().unwrap().into()
}
async fn post(server: &TestServer, path: &str, body: Value) -> Value {
    let r = server.post(path, &body).send().await.unwrap();
    let status = r.status();
    let text = r.text().await.unwrap();
    assert!(status.is_success(), "{path}: {status} {text}");
    if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap()
    }
}
async fn get(server: &TestServer, path: &str) -> Value {
    server
        .get(path)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn v2_truncated_image_recovers_preserves_files_and_accepts_new_images() {
    let mut provider = Provider::start(vec![
        Script::http_status_body(
            400,
            "Failed to load image: image file is truncated (52 bytes not processed)",
        ),
        text_script("Recovered", ""),
        text_script("New image received", ""),
    ])
    .await;
    let mut server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let file =
        |data: &str| json!({"name":"screenshot.png","uri":format!("data:image/png;base64,{data}")});
    let mut events = server.events_at("/api/event").await;
    post(&server, &format!("/api/session/{sid}/prompt"), json!({"id":"msg_bad_image","text":"Inspect this screenshot","files":[file("YnJva2Vu"),file("b3RoZXI="),{"name":"notes.txt","uri":"data:text/plain;base64,a2VlcCB0aGVzZSBub3Rlcw=="}]})).await;
    events.through("session.execution.succeeded").await;
    let rejected = provider.request().await;
    assert!(rejected
        .to_string()
        .contains("data:image/png;base64,YnJva2Vu"));
    assert!(rejected
        .to_string()
        .contains("data:image/png;base64,b3RoZXI="));
    let recovered = provider.request().await.to_string();
    assert!(!recovered.contains("data:image/png"));
    assert!(recovered.contains("Inspect this screenshot"));
    assert!(recovered.contains("keep these notes"));
    assert!(recovered.contains("contents were not read"));
    let history = get(&server, &format!("/api/session/{sid}/message")).await;
    let messages = history["data"].as_array().unwrap();
    let user = messages
        .iter()
        .find(|m| m["id"] == "msg_bad_image")
        .unwrap();
    assert_eq!(user["files"][0]["data"], "YnJva2Vu");
    assert_eq!(user["files"][1]["data"], "b3RoZXI=");
    assert!(history.to_string().contains("could not decode an image"));
    server.restart().await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_new_image","text":"Here is a replacement","files":[file("bmV3")]}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    let replay = provider.request().await.to_string();
    assert!(!replay.contains("data:image/png;base64,YnJva2Vu"));
    assert!(!replay.contains("data:image/png;base64,b3RoZXI="));
    assert!(replay.contains("data:image/png;base64,bmV3"));
    assert!(provider.requests.try_recv().is_err());
}

#[tokio::test]
async fn v2_preserves_opaque_t3_message_ids_across_retries_and_restart() {
    let mut provider = Provider::start(vec![
        text_script("T3 reply", ""),
        text_script("Long ID reply", ""),
    ])
    .await;
    let mut server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let attempt =
        "run-attempt:run:run%3Athread%3Aef6198cd-b243-4f2b-8002-14372d94b3c1%3Aordinal%3A1:attempt:1";
    let ids = [
        format!("msg_t3_turn_{sid}:{attempt}"),
        format!("msg_t3_steer_{sid}:{}", "part%3A".repeat(50)),
    ];
    assert!(ids[1].len() > 256);
    for id in &ids {
        let mut events = server.events_at("/api/event").await;
        let receipt = post(
            &server,
            &format!("/api/session/{sid}/prompt"),
            json!({"id":id,"text":"Hello T3"}),
        )
        .await;
        assert_eq!(receipt["data"]["id"], *id);
        events.through("session.execution.succeeded").await;
        provider.request().await;
    }
    server.restart().await;
    for id in &ids {
        let receipt = post(
            &server,
            &format!("/api/session/{sid}/prompt"),
            json!({"id":id,"text":"Retry"}),
        )
        .await;
        assert_eq!(receipt["data"]["id"], *id);
    }
    let history = get(&server, &format!("/api/session/{sid}/message")).await;
    for id in &ids {
        assert_eq!(
            history["data"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["id"] == *id)
                .count(),
            1
        );
    }
    let invalid = server
        .post(
            &format!("/api/session/{sid}/prompt"),
            &json!({"id":"wrong_prefix","text":"Invalid"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    assert_eq!(
        invalid.json::<Value>().await.unwrap()["message"],
        "messageID must start with msg_"
    );
}

#[tokio::test]
async fn v2_provider_metadata_avoids_discovery_and_model_reads_reuse_failed_discovery() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let remote = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/models",
                axum::routing::get(move || {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, Ordering::Relaxed);
                        (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error":{"message":"Catalog offline"}})),
                        )
                    }
                }),
            ),
        )
        .await
        .unwrap();
    });
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({"providers":{"offline":{"package":"@opencode/ai/providers/openai-compatible","settings":{"baseURL":url}}}})).await;
    let providers = get(&server, "/api/provider").await;
    assert!(providers["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["id"] == "offline"));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    for _ in 0..2 {
        let models = get(&server, "/api/model").await;
        assert!(models["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "test-model"));
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    remote.abort();
}

#[tokio::test]
async fn v2_accepts_null_optional_fields_from_t3_session_requests() {
    let mut provider = Provider::start(vec![text_script("Hello T3", "")]).await;
    let mut server = TestServer::start(&provider, json!({})).await;
    // The T3-pinned Effect client encodes omitted optional payload fields as null.
    let created = post(
        &server,
        "/api/session",
        json!({"id":null,"parentID":null,"title":null,"agent":null,"model":null,
            "location":{"directory":server.directory},"metadata":null,"permissions":null}),
    )
    .await;
    let sid = created["data"]["id"].as_str().unwrap();
    assert!(created["data"].get("parentID").is_none());
    assert!(created["data"].get("model").is_none());
    assert_eq!(created["data"]["agent"], "build");
    assert_eq!(created["data"]["title"], "New session");

    let mut events = server.events_at("/api/event").await;
    let receipt = post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":null,"text":"Hello","delivery":null,"resume":null,
            "files":null,"skills":null,"metadata":null}),
    )
    .await;
    assert!(receipt["data"]["id"].as_str().unwrap().starts_with("msg_"));
    events.through("session.execution.succeeded").await;
    provider.request().await;
    assert_eq!(
        get(&server, &format!("/api/session/{sid}")).await["data"]["title"],
        "Hello",
        "a null title must still allow automatic naming"
    );

    for body in [
        json!({"metadata":{"keep":null},"permissions":[{"action":"shell","resource":"*","effect":"ask"}]}),
        json!({"title":"T3 title","metadata":null,"permissions":null,"archived":null}),
    ] {
        server
            .client
            .patch(format!("{}/api/session/{sid}", server.url))
            .json(&body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    drop(events);
    server.restart().await;
    let saved = get(&server, &format!("/api/session/{sid}")).await;
    assert_eq!(saved["data"]["title"], "T3 title");
    assert_eq!(saved["data"]["metadata"], json!({"keep":null}));
    assert_eq!(
        saved["data"]["permissions"],
        json!([{"action":"shell","resource":"*","effect":"ask"}])
    );
    let child = post(
        &server,
        "/api/session",
        json!({"parentID":sid,"location":null}),
    )
    .await;
    assert_eq!(child["data"]["parentID"], sid);
    assert_eq!(child["data"]["location"], saved["data"]["location"]);
    for parent in [json!(false), json!(42), json!({}), json!([])] {
        let response = server
            .post("/api/session", &json!({"parentID":parent}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(
            response.json::<Value>().await.unwrap()["message"],
            "parentID must be a string"
        );
    }
}

#[tokio::test]
async fn v2_streams_native_lifecycle_and_persists_selection_instructions_and_history() {
    let mut provider = Provider::start(vec![
        text_script("Hello ", "v2"),
        text_script("Resumed", ""),
    ])
    .await;
    let mut server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    let response = server
        .client
        .put(format!(
            "{}/api/experimental/session/{sid}/instructions/entries/t3-code",
            server.url
        ))
        .json(&json!({"value":"V2_SYSTEM_SENTINEL"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let receipt = post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_t3_turn_ses:attempt:1","text":"Hello"}),
    )
    .await;
    assert_eq!(receipt["data"]["type"], "user");
    let observed = events.through("session.execution.succeeded").await;
    let types: Vec<_> = observed.iter().filter_map(|v| v["type"].as_str()).collect();
    for t in [
        "session.inbox.enqueued",
        "session.execution.started",
        "session.inbox.delivered",
        "session.step.started",
        "session.text.started",
        "session.text.delta",
        "session.text.ended",
        "session.step.ended",
    ] {
        assert!(types.contains(&t), "missing {t}: {types:?}");
    }
    let mut sequence = 0;
    for e in &observed {
        if let Some(seq) = e["durable"]["seq"].as_i64() {
            assert!(seq > sequence);
            sequence = seq;
            assert_eq!(e["durable"]["aggregateID"], sid);
        }
    }
    let request = provider.request().await;
    assert!(request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("V2_SYSTEM_SENTINEL"));
    assert!(request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["function"]["name"] == "subagent"));
    let history = get(&server, &format!("/api/session/{sid}/message")).await;
    assert_eq!(history["data"][0]["id"], "msg_t3_turn_ses:attempt:1");
    assert!(history["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["type"] == "assistant" && m["content"][0]["text"] == "Hello v2"));
    assert_eq!(
        get(&server, &format!("/api/session/{sid}")).await["data"]["outcome"],
        "succeeded"
    );
    server.restart().await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Continue"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    assert!(provider.request().await["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("V2_SYSTEM_SENTINEL"));
}

#[tokio::test]
async fn v2_deferred_inputs_are_hidden_cancelled_and_delivered_without_duplicate_execution() {
    let mut provider = Provider::start(vec![text_script("Done", "")]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_pending","text":"Keep pending","resume":false}),
    )
    .await;
    assert_eq!(
        get(&server, &format!("/api/session/{sid}/message")).await["data"],
        json!([])
    );
    assert_eq!(
        get(&server, &format!("/api/session/{sid}/inbox")).await["data"][0]["id"],
        "msg_pending"
    );
    let r = server
        .client
        .delete(format!(
            "{}/api/session/{sid}/inbox/msg_pending",
            server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_once","text":"Run"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_once","text":"Different retry"}),
    )
    .await;
    provider.request().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), provider.requests.recv())
            .await
            .is_err()
    );
    let history = get(&server, &format!("/api/session/{sid}/message")).await;
    assert!(!history["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == "msg_pending"));
}

#[tokio::test]
async fn v2_a_sandbox_refusal_leaves_no_fork() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let store = ocmini_core::store::Store::open(
        &server.root.path().join(".local/share/ocmini/ocmini.db"),
        "fork-sandbox-test",
    )
    .unwrap();
    store
        .mutate_session(&sid, |session| {
            session.sandbox = Some(json!({"preset":"off","config":{"off":"invalid"}}));
            Ok(true)
        })
        .unwrap();

    let response = server
        .post(&format!("/api/session/{sid}/fork"), &json!({}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("Sandbox"), "{body}");
    let sessions = store.list_sessions(None).unwrap();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].id, sid);
}

#[tokio::test]
#[cfg(all(feature = "sandbox", target_os = "linux"))]
async fn v2_a_runner_start_failure_leaves_no_fork() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({"sandbox":"read-only"})).await;
    let sid = session(&server).await;
    let scratch = server.root.path().join(".local/share/ocmini/sandbox");
    let saved_scratch = scratch.with_file_name("saved-sandbox");
    std::fs::rename(&scratch, &saved_scratch).unwrap();
    std::fs::write(&scratch, "obstruct new runner scratch directories").unwrap();

    let path = format!("/api/session/{sid}/fork");
    let response = server.post(&path, &json!({})).send().await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("Sandbox"), "{body}");
    let listing = get(&server, "/api/session").await;
    let sessions = listing["data"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{listing}");
    assert_eq!(sessions[0]["id"], sid);

    std::fs::remove_file(&scratch).unwrap();
    std::fs::rename(&saved_scratch, &scratch).unwrap();
    let fork = post(&server, &path, json!({})).await;
    assert_ne!(fork["data"]["id"], sid);
}

#[tokio::test]
async fn v2_history_revert_fork_move_and_pagination_preserve_files_and_instructions() {
    let provider = Provider::start(vec![text_script("A", ""), text_script("B", "")]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let file = server.directory.join("keep.txt");
    std::fs::write(&file, "unchanged").unwrap();
    let mut events = server.events_at("/api/event").await;
    for (id, text) in [("msg_a", "First"), ("msg_b", "Second")] {
        post(
            &server,
            &format!("/api/session/{sid}/prompt"),
            json!({"id":id,"text":text}),
        )
        .await;
        events.through("session.execution.succeeded").await;
    }
    let page = get(&server, &format!("/api/session/{sid}/message?limit=2")).await;
    assert_eq!(page["data"].as_array().unwrap().len(), 2);
    let cursor = page["cursor"]["next"].as_str().unwrap();
    assert!(!get(
        &server,
        &format!("/api/session/{sid}/message?cursor={cursor}")
    )
    .await["data"]
        .as_array()
        .unwrap()
        .is_empty());
    post(
        &server,
        &format!("/api/session/{sid}/revert/stage"),
        json!({"messageID":"msg_b","files":false}),
    )
    .await;
    post(
        &server,
        &format!("/api/session/{sid}/revert/commit"),
        json!({}),
    )
    .await;
    assert!(
        !get(&server, &format!("/api/session/{sid}/message")).await["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "msg_b")
    );
    assert_eq!(std::fs::read_to_string(file).unwrap(), "unchanged");
    let fork = post(&server, &format!("/api/session/{sid}/fork"), json!({})).await;
    let child = fork["data"]["id"].as_str().unwrap();
    assert_eq!(fork["data"]["cost"], 0.0);
    assert_eq!(fork["data"]["fork"]["sessionID"], sid);
    assert!(fork["data"].get("parentID").is_none());
    let destination = server.root.path().join("other");
    std::fs::create_dir(&destination).unwrap();
    post(
        &server,
        &format!("/api/session/{child}/move"),
        json!({"directory":destination}),
    )
    .await;
    events.through("session.moved").await;
    assert_eq!(
        get(&server, &format!("/api/session/{child}")).await["data"]["location"]["directory"],
        destination.to_string_lossy().as_ref()
    );
}

#[tokio::test]
async fn v2_subagent_tools_publish_child_linkage_and_native_question_forms() {
    let mut provider=Provider::start(vec![tool_script("subagent",json!({"description":"Child","prompt":"Answer","subagent_type":"general"}),"call_child"),text_script("Child result",""),tool_script("question",json!({"questions":[{"header":"Pick","question":"Which?","options":[{"label":"A","description":"Option A"}]}]}),"call_question"),text_script("Parent result","")]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Delegate and ask"}),
    )
    .await;
    let observed = events.through("form.created").await;
    assert!(observed.iter().any(|e| e["type"] == "session.tool.progress"
        && e["data"]["metadata"]["sessionID"]
            .as_str()
            .is_some_and(|id| id != sid)));
    let form = &observed.last().unwrap()["data"]["form"];
    assert!(form["id"].as_str().unwrap().starts_with("frm_"));
    let empty = server
        .post(
            &format!(
                "/api/session/{sid}/form/{}/reply",
                form["id"].as_str().unwrap()
            ),
            &json!({"answer":{"0":[]}}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), 400, "a required field needs an answer");
    post(
        &server,
        &format!(
            "/api/session/{sid}/form/{}/reply",
            form["id"].as_str().unwrap()
        ),
        json!({"answer":{"0":"A"}}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    for _ in 0..4 {
        provider.request().await;
    }
}

#[tokio::test]
#[ignore = "development-only: bun install --cwd tests/v2-client; then run this test explicitly"]
async fn official_v2_client_and_schema_conformance() {
    let provider = Provider::start(vec![
        tool_script(
            "shell",
            json!({"command":"printf sdk-shell"}),
            "call_sdk_shell",
        ),
        tool_script(
            "question",
            json!({"questions":[{"header":"Pick","question":"Which?","options":[{"label":"A","description":"Option A"}]}]}),
            "call_sdk_form",
        ),
        text_script("Native SDK reply", ""),
        text_script("T3 Effect SDK reply", ""),
    ])
    .await;
    let server = TestServer::start(&provider, json!({})).await;
    let output = Command::new("bun")
        .arg("tests/v2-client/check.ts")
        .env("OCMINI_TEST_URL", &server.url)
        .env("OCMINI_TEST_DIRECTORY", &server.directory)
        .env("OCMINI_TEST_PASSWORD", PASSWORD)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn v2_interrupt_preserves_queued_inputs_and_does_not_replay_cancelled_work() {
    let (_release, gate) = oneshot::channel();
    let mut stalled = text_script("Partial", "");
    stalled.gate = Some(gate);
    let mut provider = Provider::start(vec![
        stalled,
        text_script("Queued result", ""),
        text_script("Final result", ""),
    ])
    .await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Stall"}),
    )
    .await;
    events.through("session.text.delta").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_queued_keep","text":"Keep queued","delivery":"queue","resume":false}),
    )
    .await;
    assert_eq!(
        post(&server, &format!("/api/session/{sid}/interrupt"), json!({})).await["interrupted"],
        true
    );
    let ended = events.through("session.execution.interrupted").await;
    assert_eq!(ended.last().unwrap()["data"]["reason"], "user");
    assert_eq!(
        get(&server, &format!("/api/session/{sid}/inbox")).await["data"][0]["id"],
        "msg_queued_keep"
    );
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Continue"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    let history = get(&server, &format!("/api/session/{sid}/message")).await;
    assert!(history["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == "msg_queued_keep"));
    for _ in 0..3 {
        provider.request().await;
    }
}

#[tokio::test]
async fn v2_compaction_uses_native_shapes_and_saved_instructions_survive() {
    let mut provider = Provider::start(vec![
        text_script("Remembered", ""),
        text_script("Continuation summary", ""),
        text_script("Still remembered", ""),
    ])
    .await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Remember the fact"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    post(
        &server,
        &format!("/api/session/{sid}/compact"),
        json!({"id":"msg_compact","ocminiFocus":"Preserve the deployment decision"}),
    )
    .await;
    let compacted = events.through("session.execution.succeeded").await;
    assert!(compacted
        .iter()
        .any(|e| e["type"] == "session.compaction.started"));
    assert!(compacted
        .iter()
        .any(|e| e["type"] == "session.compaction.ended"));
    let history = get(&server, &format!("/api/session/{sid}/message")).await;
    let summary = history["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["type"] == "compaction")
        .unwrap();
    assert_eq!(summary["summary"], "Continuation summary");
    assert!(summary.get("recent").is_none());
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Recall"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    provider.request().await;
    let compact_request = provider.request().await;
    assert!(compact_request
        .to_string()
        .contains("Preserve the deployment decision"));
    assert!(provider.request().await["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["content"]
            .as_str()
            .is_some_and(|t| t.contains("Continuation summary"))));
}

#[tokio::test]
async fn v2_compaction_hook_replacement_overrides_manual_focus() {
    let mut provider =
        Provider::start(vec![text_script("answer", ""), text_script("summary", "")]).await;
    let code = r#"import json,sys
json.load(sys.stdin);print('{"set":{"prompt":"HOOK_REPLACEMENT"}}')"#;
    let server = TestServer::start(&provider, json!({"ocmini":{"hooks":{"version":1,"handlers":[{"id":"replace-compact","on":"compaction.before","command":[PYTHON,"-S","-c",code]}]}}})).await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"work"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    post(
        &server,
        &format!("/api/session/{sid}/compact"),
        json!({"id":"msg_hook_compact","ocminiFocus":"FOCUS_MUST_BE_REPLACED"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    provider.request().await;
    let request = provider.request().await.to_string();
    assert!(request.contains("HOOK_REPLACEMENT"), "{request}");
    assert!(!request.contains("FOCUS_MUST_BE_REPLACED"), "{request}");
}

#[tokio::test]
async fn v2_background_children_publish_running_metadata_and_synthetic_reports() {
    let (release, gate) = oneshot::channel();
    let mut child = text_script("Child background", "result");
    child.gate = Some(gate);
    let mut provider=Provider::start(vec![tool_script("subagent",json!({"agent":"general","description":"Background child","prompt":"Work","background":true}),"call_background"),child,text_script("Parent paused", ""),text_script("Report handled", "")]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Run background"}),
    )
    .await;
    let initial = events.through("session.execution.succeeded").await;
    assert!(initial.iter().any(
        |e| e["type"] == "session.tool.success" && e["data"]["metadata"]["status"] == "running"
    ));
    release.send(()).unwrap();
    let mut report = None;
    for _ in 0..100 {
        let e = events.next().await;
        if e["type"] == "session.inbox.enqueued" && e["data"]["item"]["type"] == "synthetic" {
            report = Some(e);
            break;
        }
    }
    let report = report.expect("No background report");
    assert_eq!(
        report["data"]["item"]["payload"]["metadata"]["source"],
        "subagent"
    );
    assert!(report["data"]["item"]["payload"]["metadata"]["childID"]
        .as_str()
        .unwrap()
        .starts_with("ses_"));
    for _ in 0..4 {
        provider.request().await;
    }
}

#[tokio::test]
async fn v2_native_configuration_and_shell_permission_rules_reach_the_model() {
    let mut provider = Provider::start(vec![
        tool_script("shell", json!({"command":"echo v2-shell"}), "call_shell"),
        text_script("Allowed", ""),
    ])
    .await;
    let server=TestServer::start(&provider,json!({"model":{"providerID":"mock","model":"test-model"},"providers":{"mock":{"package":"@opencode/ai/providers/openai-compatible","settings":{"baseURL":provider.url},"models":{"test-model":{"variants":[{"id":"focused","settings":{"reasoningEffort":"high"}}]}}}}})).await;
    let sid = session(&server).await;
    let response = server
        .client
        .patch(format!("{}/api/session/{sid}", server.url))
        .json(&json!({"permissions":[{"action":"shell","resource":"*","effect":"ask"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    post(
        &server,
        &format!("/api/session/{sid}/model"),
        json!({"model":{"providerID":"mock","id":"test-model","variant":"focused"}}),
    )
    .await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Run shell"}),
    )
    .await;
    let asked = events.through("permission.asked").await;
    let request = &asked.last().unwrap()["data"];
    assert_eq!(request["action"], "shell");
    assert_eq!(
        get(&server, &format!("/api/session/{sid}/permission")).await["data"][0]["id"],
        request["id"]
    );
    let loc = format!(
        "location[directory]={}",
        encode_directory(&server.directory)
    );
    assert_eq!(
        get(&server, &format!("/api/permission/request?{loc}")).await["data"][0]["id"],
        request["id"]
    );
    post(
        &server,
        &format!(
            "/api/session/{sid}/permission/{}/reply",
            request["id"].as_str().unwrap()
        ),
        json!({"decision":"once"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    assert_eq!(provider.request().await["reasoning_effort"], "high");
    provider.request().await;
}

#[tokio::test]
#[cfg(unix)]
async fn v2_mcp_registration_reuses_the_connection_and_removal_stops_tools() {
    let mut provider = Provider::start(vec![
        tool_script("runtime_echo_value", json!({}), "call_mcp"),
        text_script("MCP complete", ""),
    ])
    .await;
    let server = TestServer::start(&provider, json!({})).await;
    let config = super::mcp::local_mcp()["mcp"]["probe"].clone();
    for _ in 0..2 {
        let response = server
            .client
            .put(format!("{}/api/experimental/mcp/runtime", server.url))
            .json(&json!({"config":config}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204, "{}", response.text().await.unwrap());
    }
    assert_eq!(super::mcp::mcp_spawns(&server).len(), 1);
    let loc = format!(
        "location[directory]={}",
        encode_directory(&server.directory)
    );
    let listed = get(&server, &format!("/api/mcp?{loc}")).await;
    assert_eq!(
        listed["data"],
        json!([{"name":"runtime","status":{"status":"connected"}}])
    );
    assert_eq!(
        server
            .post(
                &format!("/api/experimental/mcp/runtime/disconnect?{loc}"),
                &json!({}),
            )
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(
        get(&server, &format!("/api/mcp?{loc}")).await["data"],
        json!([{"name":"runtime","status":{"status":"disabled"}}])
    );
    assert_eq!(
        server
            .post(
                &format!("/api/experimental/mcp/runtime/connect?{loc}"),
                &json!({}),
            )
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Use MCP"}),
    )
    .await;
    let observed = events.through("session.execution.succeeded").await;
    assert!(observed.iter().any(
        |e| e["type"] == "session.tool.success" && e["data"]["content"][0]["text"] == "global"
    ));
    provider.request().await;
    provider.request().await;
    let response = server
        .client
        .delete(format!("{}/api/experimental/mcp/runtime", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(get(&server, "/mcp").await, json!({}));
    let response = server
        .client
        .put(format!("{}/api/experimental/mcp/broken", server.url))
        .json(&json!({"config":{"type":"local","command":["/no-such-ocmini-test-command"]}}))
        .send()
        .await
        .unwrap();
    assert!(!response.status().is_success());
}

#[tokio::test]
async fn v2_rejection_settles_only_the_current_step() {
    let calls = ["one", "two"].into_iter().enumerate().map(|(index, name)|
        json!({"index":index,"id":format!("call_{name}"),"type":"function","function":{"name":"shell","arguments":json!({"command":format!("touch {name}")}).to_string()}})
    ).collect::<Vec<_>>();
    let mut provider = Provider::start(vec![
        Script::ok(vec![
            json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":usage()}),
        ]),
        tool_script("shell", json!({"command":"touch later"}), "call_later"),
        text_script("Done", ""),
    ]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    server
        .client
        .patch(format!("{}/api/session/{sid}", server.url))
        .json(&json!({"permissions":[{"action":"shell","resource":"*","effect":"ask"}]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Run commands"}),
    )
    .await;
    events.through("permission.asked").await;
    events.through("permission.asked").await;
    let pending = get(&server, &format!("/api/session/{sid}/permission")).await;
    let requests = pending["data"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    let id = requests[0]["id"].as_str().unwrap();
    post(
        &server,
        &format!("/api/session/{sid}/permission/{id}/reply"),
        json!({"decision":"reject"}),
    )
    .await;
    let observed = events.through("permission.asked").await;
    let later = observed.last().unwrap()["data"]["id"].as_str().unwrap();
    post(
        &server,
        &format!("/api/session/{sid}/permission/{later}/reply"),
        json!({"decision":"once"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    for _ in 0..3 {
        provider.request().await;
    }
    assert!(!server.directory.join("one").exists());
    assert!(!server.directory.join("two").exists());
    assert!(server.directory.join("later").exists());
}

#[tokio::test]
async fn v2_permission_denial_feedback_reaches_the_model_without_executing_the_tool() {
    let mut provider = Provider::start(vec![
        tool_script(
            "shell",
            json!({"command":"touch denied-file"}),
            "call_denied",
        ),
        text_script("Understood", ""),
    ])
    .await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    server
        .client
        .patch(format!("{}/api/session/{sid}", server.url))
        .json(&json!({"permissions":[{"action":"shell","resource":"*","effect":"ask"}]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Create file"}),
    )
    .await;
    let observed = events.through("permission.asked").await;
    let id = observed.last().unwrap()["data"]["id"].as_str().unwrap();
    post(
        &server,
        &format!("/api/session/{sid}/permission/{id}/reply"),
        json!({"decision":"reject","message":"Explain the change first"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    provider.request().await;
    let next = provider.request().await;
    assert!(next["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "tool"
            && m["content"]
                .as_str()
                .is_some_and(|text| text.contains("Explain the change first"))));
    assert!(!server.directory.join("denied-file").exists());
}

#[tokio::test]
async fn v2_failed_compaction_settles_with_native_failure_and_history() {
    let provider = Provider::start(vec![
        text_script("Initial context", ""),
        Script::http_status_body(400, "Cannot summarize"),
    ])
    .await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Start"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    post(&server, &format!("/api/session/{sid}/compact"), json!({})).await;
    let observed = events.through("session.execution.failed").await;
    let failed = observed
        .iter()
        .find(|e| e["type"] == "session.compaction.failed")
        .expect("native compaction failure");
    assert_eq!(failed["data"]["reason"], "manual");
    assert!(!observed
        .iter()
        .any(|e| e["type"] == "session.compaction.ended"));
    let history = get(&server, &format!("/api/session/{sid}/message")).await;
    assert!(history["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["type"] == "compaction" && m["status"] == "failed" && m["reason"] == "manual"));
}

#[tokio::test]
async fn v2_cascade_deletion_preserves_hook_vetoes_before_removing_children() {
    let provider = Provider::start(vec![]).await;
    let config = json!({"ocmini":{"hooks":{"version":1,"handlers":[{"id":"veto-parent-delete","on":"session.delete.before","command":[PYTHON,"-S","-c","import json,sys; r=json.load(sys.stdin); print(json.dumps({'deny':'Keep this parent'} if not r['input']['info'].get('parentID') else {}))"]}]}}});
    let server = TestServer::start(&provider, config).await;
    let sid = session(&server).await;
    let child = post(&server, "/api/session", json!({"parentID":sid})).await["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let response = server
        .client
        .delete(format!("{}/api/session/{sid}", server.url))
        .send()
        .await
        .unwrap();
    assert!(!response.status().is_success());
    assert_eq!(
        get(&server, &format!("/api/session/{sid}")).await["data"]["id"],
        sid
    );
    assert_eq!(
        get(&server, &format!("/api/session/{child}")).await["data"]["parentID"],
        sid
    );
}

#[tokio::test]
async fn v2_adopts_legacy_history_and_revert_clear_wakes_real_pending_work() {
    let mut provider = Provider::start(vec![
        text_script("Legacy answer", ""),
        text_script("Native continuation", ""),
    ])
    .await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = server.session(allow()).await;
    let old = server
        .post(
            &format!("/session/{sid}/message"),
            &prompt("msg_legacy_seed", "Keep my context"),
        )
        .send()
        .await
        .unwrap();
    assert!(old.status().is_success());
    let history = get(&server, &format!("/api/session/{sid}/message")).await;
    assert!(history["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["type"] == "assistant" && m["content"][0]["text"] == "Legacy answer"));
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_native_pending","text":"Continue my context","resume":false}),
    )
    .await;
    let mut events = server.events_at("/api/event").await;
    let response = server
        .client
        .delete(format!("{}/api/session/{sid}/revert", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let observed = events.through("session.execution.succeeded").await;
    assert!(observed
        .iter()
        .any(|e| e["type"] == "session.text.ended" && e["data"]["text"] == "Native continuation"));
    assert!(
        get(&server, &format!("/api/session/{sid}/inbox")).await["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    provider.request().await;
    let next = provider.request().await;
    assert!(next["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "assistant" && m["content"] == "Legacy answer"));
}

#[tokio::test]
async fn v2_session_pages_keep_filters_and_can_page_backwards_with_tied_timestamps() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let mut ids = Vec::new();
    for _ in 0..7 {
        ids.push(session(&server).await);
    }
    let path = server.root.path().join(".local/share/ocmini/ocmini.db");
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute(
        "UPDATE session SET time_updated=100,json=json_set(json,'$.time.updated',100)",
        [],
    )
    .unwrap();
    ids.sort();
    let first = get(
        &server,
        "/api/session?limit=2&order=asc&parentID=null&search=V2",
    )
    .await;
    assert_eq!(first["data"][0]["id"], ids[0]);
    assert_eq!(first["data"][1]["id"], ids[1]);
    assert!(first["cursor"].get("previous").is_none());
    let next = first["cursor"]["next"].as_str().unwrap();
    let second = get(&server, &format!("/api/session?limit=2&cursor={next}")).await;
    assert_eq!(second["data"][0]["id"], ids[2]);
    let previous = second["cursor"]["previous"].as_str().unwrap();
    let back = get(&server, &format!("/api/session?limit=2&cursor={previous}")).await;
    assert_eq!(back["data"], first["data"]);
    let mut collected = first["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let mut page = first;
    while let Some(next) = page["cursor"]["next"].as_str() {
        page = get(&server, &format!("/api/session?limit=2&cursor={next}")).await;
        collected.extend(
            page["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["id"].as_str().unwrap().to_owned()),
        );
    }
    assert_eq!(collected, ids);
    assert!(
        get(&server, "/api/session?search=no-such-title").await["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    for query in [
        "limit=0",
        "order=wrong",
        "archived=maybe",
        "cursor=invalid",
        "project=global&subpath=child",
    ] {
        assert_eq!(
            server
                .get(&format!("/api/session?{query}"))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
    }
}

#[tokio::test]
async fn v2_archive_filters_and_native_update_events_survive_restart() {
    let provider = Provider::start(vec![]).await;
    let mut server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let mut events=server.events_at("/api/event?types=session.archived&types=session.unarchived&types=session.metadata.updated&types=session.renamed").await;
    let patch = |body: Value| {
        server
            .client
            .patch(format!("{}/api/session/{sid}", server.url))
            .json(&body)
            .send()
    };
    patch(json!({"archived":true,"metadata":{"source":"archive-test"}}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let observed = events.through("session.archived").await;
    assert!(observed
        .iter()
        .any(|e| e["type"] == "session.metadata.updated"));
    assert!(!observed.iter().any(|e| e["type"] == "session.renamed"));
    let archived =
        get(&server, &format!("/api/session/{sid}")).await["data"]["time"]["archived"].clone();
    assert!(archived.is_number());
    let before_time =
        get(&server, &format!("/api/session/{sid}")).await["data"]["time"]["updated"].clone();
    patch(json!({"archived":true,"title":null,"metadata":null,"permissions":null}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        get(&server, &format!("/api/session/{sid}")).await["data"]["time"]["updated"],
        before_time,
        "repeating archive state is a no-op"
    );
    assert_eq!(
        get(&server, &format!("/api/session/{sid}")).await["data"]["time"]["archived"],
        archived
    );
    assert_eq!(
        get(&server, "/api/session?archived=true").await["data"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(get(&server, "/api/session?archived=false").await["data"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        patch(json!({"archived":"yes"})).await.unwrap().status(),
        400
    );
    drop(events);
    server.restart().await;
    assert_eq!(
        get(&server, &format!("/api/session/{sid}")).await["data"]["time"]["archived"],
        archived
    );
    let mut events = server
        .events_at("/api/event?types=session.archived&types=session.unarchived")
        .await;
    server
        .client
        .patch(format!("{}/api/session/{sid}", server.url))
        .json(&json!({"archived":false}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(events.next().await["type"], "session.unarchived");
    assert!(
        get(&server, &format!("/api/session/{sid}")).await["data"]["time"]
            .get("archived")
            .is_none()
    );
    assert!(get(&server, "/api/session?archived=true").await["data"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn v2_catalog_mcp_config_and_validation_endpoints() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let loc = format!(
        "location[directory]={}",
        encode_directory(&server.directory)
    );

    let info = get(&server, "/api/info").await;
    assert_eq!(info["urls"], json!([server.url]));

    let config = get(&server, &format!("/api/config?{loc}")).await;
    let entries = config.as_array().unwrap();
    assert!(!entries.is_empty());
    assert!(entries
        .iter()
        .all(|entry| entry["type"] == "document" && entry["info"].is_object()));

    let default_model = get(&server, &format!("/api/model/default?{loc}")).await;
    assert_eq!(default_model["data"]["providerID"], "mock");
    assert_eq!(default_model["data"]["id"], "test-model");

    let prov = get(&server, &format!("/api/provider/mock?{loc}")).await;
    assert_eq!(prov["data"]["id"], "mock");
    let missing_prov = server
        .get(&format!("/api/provider/missing?{loc}"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_prov.status(), 404);
    assert_eq!(
        missing_prov.json::<Value>().await.unwrap()["_tag"],
        "ProviderNotFoundError"
    );

    let agent = get(&server, &format!("/api/agent/reviewer?{loc}")).await;
    assert_eq!(agent["data"]["id"], "reviewer");
    let missing_agent = server
        .get(&format!("/api/agent/missing?{loc}"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_agent.status(), 404);
    assert_eq!(
        missing_agent.json::<Value>().await.unwrap()["_tag"],
        "AgentNotFoundError"
    );

    let mcp_list = get(&server, &format!("/api/mcp?{loc}")).await;
    assert_eq!(mcp_list["data"], json!([]));
    for op in ["connect", "disconnect"] {
        let resp = server
            .post(
                &format!("/api/experimental/mcp/missing/{op}?{loc}"),
                &json!({}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        assert_eq!(
            resp.json::<Value>().await.unwrap()["_tag"],
            "McpServerNotFoundError"
        );
    }

    for invalid_body in [
        json!({"agent": "no-such-agent"}),
        json!({"title": 123}),
        json!({"model": {"providerID": "mock", "id": "test-model", "variant": ""}}),
        json!({"model": {"providerID": "mock", "id": "test-model", "variant": 42}}),
    ] {
        assert_eq!(
            server
                .post("/api/session", &invalid_body)
                .send()
                .await
                .unwrap()
                .status(),
            400,
            "{invalid_body}"
        );
    }
}

#[tokio::test]
async fn v2_message_pagination_get_context_inbox_skills_command_and_form_events() {
    let mut provider = Provider::start(vec![
        text_script("First reply", ""),
        tool_script(
            "question",
            json!({"questions":[
                {"header":"Pick one","question":"Single?","options":[{"label":"A","description":"Option A"},{"label":"B","description":"Option B"}]},
                {"header":"Pick many","question":"Multi?","multiple":true,"options":[{"label":"X","description":"Option X"},{"label":"Y","description":"Option Y"}]}
            ]}),
            "ask_both",
        ),
        text_script("After form", ""),
        text_script("Command reply", ""),
        text_script("Woken reply", ""),
    ])
    .await;
    let server = TestServer::start(
        &provider,
        json!({
            "command": {"ping": {"description": "Zero-arg command", "template": "PING_TEMPLATE $ARGUMENTS"}}
        }),
    )
    .await;
    std::fs::create_dir_all(server.directory.join(".opencode/skills/demo")).unwrap();
    std::fs::write(
        server.directory.join(".opencode/skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: Demo skill\n---\nSKILL_SECRET_BODY",
    )
    .unwrap();
    let sid = session(&server).await;

    // 1. Prompt with explicit skill: skill content reaches model without polluting user text in v2 history.
    let admitted = post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_skill","text":"Hello","skills":[{"id":"demo"}]}),
    )
    .await;
    assert_eq!(admitted["data"]["id"], "msg_skill");
    server
        .post(&format!("/api/experimental/session/{sid}/wait"), &json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let req = provider.request().await.to_string();
    assert!(req.contains("SKILL_SECRET_BODY"), "{req}");

    let single = get(&server, &format!("/api/session/{sid}/message/msg_skill")).await;
    assert_eq!(single["data"]["text"], "Hello");
    assert!(
        !single["data"]["text"]
            .as_str()
            .unwrap()
            .contains("SKILL_SECRET_BODY"),
        "{single}"
    );
    let missing_msg = server
        .get(&format!("/api/session/{sid}/message/msg_missing"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_msg.status(), 404);
    assert_eq!(
        missing_msg.json::<Value>().await.unwrap()["_tag"],
        "MessageNotFoundError"
    );

    // 2. Exact boundary pagination must NOT emit a spurious cursor.next, and ?type= filters cleanly.
    let all = get(&server, &format!("/api/session/{sid}/message?limit=50")).await;
    let total = all["data"].as_array().unwrap().len();
    assert!(total >= 2);
    let exact = get(
        &server,
        &format!("/api/session/{sid}/message?limit={total}"),
    )
    .await;
    assert_eq!(exact["data"].as_array().unwrap().len(), total);
    assert!(
        exact["cursor"].get("next").is_none(),
        "exact boundary must not emit empty next cursor: {exact}"
    );
    let only_assistant = get(
        &server,
        &format!("/api/session/{sid}/message?type=assistant&limit=10"),
    )
    .await;
    assert_eq!(only_assistant["data"].as_array().unwrap().len(), 1);
    assert_eq!(only_assistant["data"][0]["type"], "assistant");
    assert!(only_assistant["cursor"].get("next").is_none());

    // 3. Context endpoint returns active messages.
    let context = get(&server, &format!("/api/session/{sid}/context")).await;
    assert_eq!(context["data"].as_array().unwrap().len(), total);

    // 4. form.replied SSE event emits string for single-select and array for multiselect.
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_form","text":"Ask me"}),
    )
    .await;
    let created_form = events.through("form.created").await.pop().unwrap();
    let form_id = created_form["data"]["form"]["id"].as_str().unwrap();
    server
        .post(
            &format!("/api/session/{sid}/form/{form_id}/reply"),
            &json!({"answer":{"0":"A","1":["X","Y"]}}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let replied = events.through("form.replied").await.pop().unwrap();
    assert_eq!(replied["data"]["answer"]["0"], json!("A"));
    assert_eq!(replied["data"]["answer"]["1"], json!(["X", "Y"]));
    events.through("session.execution.succeeded").await;
    let _ = provider.request().await;
    let _ = provider.request().await;

    // 5. Command with omitted text works and commits any staged revert first.
    post(
        &server,
        &format!("/api/session/{sid}/revert/stage"),
        json!({"messageID":"msg_form","files":false}),
    )
    .await;
    // A prompt the server rejects must not commit the staged revert.
    let rejected = server
        .post(
            &format!("/api/session/{sid}/prompt"),
            &json!({"id":"not-a-message-id","text":"Rejected"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    assert_eq!(
        server
            .get(&format!("/api/session/{sid}/message/msg_form"))
            .send()
            .await
            .unwrap()
            .status(),
        200,
        "a rejected prompt keeps the staged revert's history"
    );
    assert_eq!(
        get(&server, &format!("/api/session/{sid}")).await["data"]["revert"]["messageID"],
        "msg_form"
    );
    server
        .post(
            &format!("/api/session/{sid}/command"),
            &json!({"name":"ping"}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    server
        .post(&format!("/api/experimental/session/{sid}/wait"), &json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let cmd_req = provider.request().await.to_string();
    assert!(cmd_req.contains("PING_TEMPLATE"));
    assert_eq!(
        server
            .get(&format!("/api/session/{sid}/message/msg_form"))
            .send()
            .await
            .unwrap()
            .status(),
        404,
        "staged revert must be committed before running a command"
    );

    // 6. PATCH /api/session/{sid}/inbox/{id} updates delivery to steer and wakes execution.
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_parked","text":"Wake me","delivery":"queue","resume":false}),
    )
    .await;
    assert_eq!(
        get(&server, &format!("/api/session/{sid}/inbox")).await["data"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    server
        .client
        .patch(format!("{}/api/session/{sid}/inbox/msg_parked", server.url))
        .json(&json!({"delivery":"steer"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    server
        .post(&format!("/api/experimental/session/{sid}/wait"), &json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let woken = provider.request().await.to_string();
    assert!(woken.contains("Wake me"));
    assert!(
        get(&server, &format!("/api/session/{sid}/inbox")).await["data"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// Each provider message rendered as text, in request order.
fn request_texts(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(Value::to_string)
        .collect()
}
fn position(texts: &[String], needle: &str) -> Option<usize> {
    texts.iter().position(|text| text.contains(needle))
}

#[tokio::test]
async fn v2_steers_overtake_queued_input_without_exposing_or_losing_context() {
    let (release, gate) = oneshot::channel();
    let mut stalled = text_script("First answer", "");
    stalled.gate = Some(gate);
    let mut provider = Provider::start(vec![
        stalled,
        text_script("Steer answer", ""),
        text_script("Queued answer", ""),
    ])
    .await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Start"}),
    )
    .await;
    events.through("session.text.delta").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_queued","text":"Queued input","delivery":"queue"}),
    )
    .await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_steer","text":"Steering input"}),
    )
    .await;
    release.send(()).unwrap();
    provider.request().await;
    let steer = request_texts(&provider.request().await);
    assert!(position(&steer, "Steering input").is_some());
    assert!(
        position(&steer, "Queued input").is_none(),
        "undelivered input must not reach the model early: {steer:?}"
    );
    let queued = request_texts(&provider.request().await);
    let answer = position(&queued, "Steer answer").expect("the steer's exchange stays in context");
    let input = position(&queued, "Queued input").unwrap();
    assert!(
        answer < input,
        "queued input follows the work it waited for: {queued:?}"
    );
    assert_eq!(input, queued.len() - 1);
    events.through("session.execution.succeeded").await;
    let history = get(&server, &format!("/api/session/{sid}/message")).await;
    let ids: Vec<_> = history["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    let steer_at = ids.iter().position(|id| *id == "msg_steer").unwrap();
    let queued_at = ids.iter().position(|id| *id == "msg_queued").unwrap();
    assert!(
        steer_at < queued_at,
        "history follows delivery order: {ids:?}"
    );
}

#[tokio::test]
async fn v2_compaction_during_a_turn_keeps_the_queued_prompt() {
    let (release, gate) = oneshot::channel();
    let mut near_limit = Script::ok(vec![
        json!({"choices": [{"index": 0, "delta": {"content": "working"}, "finish_reason": null}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 31000, "completion_tokens": 100}}),
    ]);
    near_limit.gate = Some(gate);
    let mut provider = Provider::start(vec![
        near_limit,
        text_script("Summary ", "text"),
        text_script("Queued ", "answer"),
    ])
    .await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Start"}),
    )
    .await;
    events.through("session.text.delta").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_after","text":"Prompt admitted mid-turn","delivery":"queue"}),
    )
    .await;
    release.send(()).unwrap();
    provider.request().await;
    let summary = provider.request().await;
    assert!(summary["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("Summarize the conversation"));
    let next = request_texts(&provider.request().await);
    assert!(position(&next, "Continuation summary").is_some());
    assert_eq!(
        position(&next, "Prompt admitted mid-turn"),
        Some(next.len() - 1),
        "the prompt being executed must reach the model: {next:?}"
    );
}

#[tokio::test]
async fn v2_a_move_waits_for_input_queued_before_it() {
    let (release, gate) = oneshot::channel();
    let mut stalled = text_script("First", "");
    stalled.gate = Some(gate);
    let mut provider = Provider::start(vec![stalled, text_script("Queued answer", "")]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let destination = server.root.path().join("destination-dir");
    std::fs::create_dir(&destination).unwrap();
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Start"}),
    )
    .await;
    events.through("session.text.delta").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Queued before the move","delivery":"queue"}),
    )
    .await;
    post(
        &server,
        &format!("/api/session/{sid}/move"),
        json!({"directory":destination}),
    )
    .await;
    release.send(()).unwrap();
    provider.request().await;
    let queued = provider.request().await;
    let system = queued["messages"][0].to_string();
    assert!(
        !system.contains("destination-dir"),
        "earlier input runs in the original directory: {system}"
    );
    events.through("session.moved").await;
    let moves = get(
        &server,
        &format!("/api/session/{sid}/message?type=location-switched"),
    )
    .await;
    assert_eq!(
        moves["data"][0]["location"]["directory"],
        destination.to_string_lossy().as_ref()
    );
}

#[tokio::test]
async fn v2_pending_input_survives_rewind_and_is_not_forked_or_listed() {
    let provider = Provider::start(vec![text_script("Answer", "")]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_first","text":"First"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_paused","text":"Paused","resume":false}),
    )
    .await;
    let hidden = server
        .get(&format!("/api/session/{sid}/message/msg_paused"))
        .send()
        .await
        .unwrap();
    assert_eq!(hidden.status(), 404);
    let stage = server
        .post(
            &format!("/api/session/{sid}/revert/stage"),
            &json!({"messageID":"msg_paused","files":false}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(stage.status(), 404, "a pending input is not a rewind point");
    let fork = post(&server, &format!("/api/session/{sid}/fork"), json!({})).await;
    let child = fork["data"]["id"].as_str().unwrap();
    let boundary = &fork["data"]["fork"]["boundary"];
    assert_eq!(boundary["type"], "through");
    assert!(!boundary["messageID"].as_str().unwrap().is_empty());
    assert_ne!(boundary["messageID"], "msg_paused");
    let copied = get(&server, &format!("/api/session/{child}/message"))
        .await
        .to_string();
    assert!(
        !copied.contains("Paused"),
        "pending input is not copied: {copied}"
    );
    post(
        &server,
        &format!("/api/session/{sid}/revert/stage"),
        json!({"messageID":"msg_first","files":false}),
    )
    .await;
    post(
        &server,
        &format!("/api/session/{sid}/revert/commit"),
        json!({}),
    )
    .await;
    assert_eq!(
        get(&server, &format!("/api/session/{sid}/inbox")).await["data"][0]["id"],
        "msg_paused"
    );
    // A session whose only input is pending has nothing to fork through.
    let empty = session(&server).await;
    post(
        &server,
        &format!("/api/session/{empty}/prompt"),
        json!({"text":"Only pending","resume":false}),
    )
    .await;
    let fork = post(&server, &format!("/api/session/{empty}/fork"), json!({})).await;
    assert!(fork["data"].get("fork").is_none(), "{fork}");
}

#[tokio::test]
async fn v2_controls_default_agents_errors_and_attachments_are_validated() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({"default_agent":"plan"})).await;
    let created = post(
        &server,
        "/api/session",
        json!({"location":{"directory":server.directory}}),
    )
    .await;
    assert_eq!(created["data"]["agent"], "plan");
    let sid = created["data"]["id"].as_str().unwrap().to_owned();
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_user_input","text":"Hold","resume":false}),
    )
    .await;
    let conflict = server
        .post(
            &format!("/api/session/{sid}/compact"),
            &json!({"id":"msg_user_input"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 409);
    let malformed = server
        .client
        .post(format!("{}/api/session", server.url))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 400);
    assert_eq!(
        malformed.json::<Value>().await.unwrap()["_tag"],
        "InvalidRequestError"
    );
    let numeric = server
        .post("/api/session", &json!({"location":{"directory":42}}))
        .send()
        .await
        .unwrap();
    assert_eq!(numeric.status(), 400);
    let remote = server
        .post(
            &format!("/api/session/{sid}/prompt"),
            &json!({"text":"See","resume":false,"files":[{"uri":"https://example.com/a.txt","name":"a.txt"}]}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(remote.status(), 400);
    let receipt = post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Read","resume":false,"files":[{"uri":"data:text/plain,hello%20world","name":"a.txt"}]}),
    )
    .await;
    let data = receipt["data"]["payload"]["files"][0]["data"]
        .as_str()
        .unwrap_or_else(|| panic!("{receipt}"));
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap(),
        b"hello world"
    );
}

#[tokio::test]
async fn v2_agent_alias_keeps_the_task_hook_contract() {
    let mut provider = Provider::start(vec![
        tool_script(
            "subagent",
            json!({"description":"Child","prompt":"Answer","agent":"general"}),
            "call_alias",
        ),
        text_script("Child result", ""),
        text_script("Parent result", ""),
    ])
    .await;
    let hook = r#"import json,sys
r=json.load(sys.stdin);assert r['input']['subagent_type']=='general';print(json.dumps({'set':{'subagent_type':'explore'}}))"#;
    let server = TestServer::start(
        &provider,
        json!({"ocmini":{"hooks":{"version":1,"admissionChainTimeoutMs":5000,"handlers":[
            {"id":"task-spawn","on":"task.spawn.before","command":[PYTHON,"-S","-c",hook]}
        ]}}}),
    )
    .await;
    let sid = session(&server).await;
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"text":"Delegate"}),
    )
    .await;
    events.through("session.execution.succeeded").await;
    provider.request().await;
    let child = provider.request().await;
    assert!(child.to_string().contains("Answer"), "{child}");
    let parent = provider.request().await;
    assert!(parent.to_string().contains("Child result"), "{parent}");
}

#[tokio::test]
async fn v2_a_delete_refused_for_remote_work_keeps_local_queues() {
    let (release, gate) = oneshot::channel();
    let mut stalled = text_script("Child working", "");
    stalled.gate = Some(gate);
    let mut provider = Provider::start(vec![stalled, text_script("Queued done", "")]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let root = session(&server).await;
    let child = post(
        &server,
        "/api/session",
        json!({"parentID":root,"model":{"id":"test-model","providerID":"mock"}}),
    )
    .await["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut events = server.events_at("/api/event").await;
    post(
        &server,
        &format!("/api/session/{child}/prompt"),
        json!({"text":"Work"}),
    )
    .await;
    events.through("session.text.delta").await;
    post(
        &server,
        &format!("/api/session/{child}/prompt"),
        json!({"id":"msg_child_queued","text":"Keep me","delivery":"queue"}),
    )
    .await;
    // Another instance is running the root.
    rusqlite::Connection::open(server.root.path().join(".local/share/ocmini/ocmini.db"))
    .unwrap()
    .execute_batch(&format!(
        "INSERT INTO owner(session_id,instance_id,lease_expires,lease_token) VALUES('{root}','other-instance',9223372036854775000,'other:lease');
         UPDATE session SET busy=1 WHERE id='{root}';"
    ))
    .unwrap();
    let refused = server
        .client
        .delete(format!("{}/api/session/{root}", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 409);
    assert_eq!(
        get(&server, &format!("/api/session/{child}/inbox")).await["data"][0]["id"],
        "msg_child_queued",
        "a refused delete leaves acknowledged work in place"
    );
    release.send(()).unwrap();
    provider.request().await;
    provider.request().await;
}

#[tokio::test]
async fn v2_a_create_retry_completes_a_partial_session_with_its_selections() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let body = json!({"id":"ses_partial_create","location":{"directory":server.directory},
        "model":{"id":"test-model","providerID":"mock","variant":"high"}});
    post(&server, "/api/session", body.clone()).await;
    // The first attempt stopped after storing the session row.
    rusqlite::Connection::open(server.root.path().join(".local/share/ocmini/ocmini.db"))
        .unwrap()
        .execute(
            "DELETE FROM v2_state WHERE session_id='ses_partial_create'",
            [],
        )
        .unwrap();
    let retried = post(&server, "/api/session", body).await;
    assert_eq!(retried["data"]["agent"], "build", "{retried}");
    assert_eq!(retried["data"]["model"]["id"], "test-model", "{retried}");
    assert_eq!(retried["data"]["model"]["variant"], "high", "{retried}");
}

#[tokio::test]
async fn v2_a_prompt_and_a_control_racing_with_one_id_do_not_share_a_receipt() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    for round in 0..10 {
        let id = format!("msg_race_{round}");
        let prompt = server
            .post(
                &format!("/api/session/{sid}/prompt"),
                &json!({"id":id,"text":"Hold","resume":false}),
            )
            .send();
        let compact = server
            .post(
                &format!("/api/session/{sid}/compact"),
                &json!({"id":id,"resume":false}),
            )
            .send();
        let (prompt, compact) = tokio::join!(prompt, compact);
        let mut statuses = [prompt.unwrap().status(), compact.unwrap().status()];
        statuses.sort();
        assert_eq!(statuses, [200, 409], "round {round}");
    }
}

#[tokio::test]
async fn v2_a_retracted_prompt_is_not_a_fork_boundary() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let sid = session(&server).await;
    post(
        &server,
        &format!("/api/session/{sid}/prompt"),
        json!({"id":"msg_retracted","text":"Never mind","resume":false}),
    )
    .await;
    let retracted = server
        .client
        .delete(format!(
            "{}/api/session/{sid}/inbox/msg_retracted",
            server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(retracted.status(), 204);
    for path in ["fork", "revert/stage"] {
        let response = server
            .post(
                &format!("/api/session/{sid}/{path}"),
                &json!({"before":"msg_retracted","messageID":"msg_retracted","files":false}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "{path}");
    }
}
