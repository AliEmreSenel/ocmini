use super::*;

fn query(value: &Path) -> String {
    value
        .to_string_lossy()
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

async fn post(server: &TestServer, path: &str, body: Value) -> Value {
    json_of(server.post(path, &body).send().await.unwrap(), 200).await
}

async fn json_of(response: reqwest::Response, status: u16) -> Value {
    let actual = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(actual, status, "{text}");
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn web_interface_shares_the_password_gate_and_serves_the_page() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let anonymous = reqwest::get(format!("{}/", server.url)).await.unwrap();
    assert_eq!(
        anonymous.status(),
        401,
        "the page sits behind the server password"
    );
    let page = server.get("/").send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.text().await.unwrap().contains("/web/app.js"));
}

#[tokio::test]
async fn web_status_exposes_a_remote_turn_finished_between_idle_polls() {
    let provider = Provider::start(vec![text_script("Remote reply", "")]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let created = post(
        &server,
        "/api/session",
        json!({"title":"Remote watch test","location":{"directory":server.directory}}),
    )
    .await;
    let sid = created["data"]["id"].as_str().unwrap();
    let status_path = format!("/web/api/session/{sid}/status");
    let status = || async { json_of(server.get(&status_path).send().await.unwrap(), 200).await };
    assert_eq!(
        status().await,
        json!({"busy":false,"local":false,"latestMessageID":null})
    );

    let (mut sibling, sibling_url) = launch(server.root.path(), &server.directory).await;
    let prompt = |body: Value| {
        server
            .client
            .post(format!("{sibling_url}/api/session/{sid}/prompt"))
            .json(&body)
            .send()
    };
    json_of(
        prompt(json!({"text":"Quick remote turn"})).await.unwrap(),
        200,
    )
    .await;
    let settled = server
        .client
        .post(format!("{sibling_url}/api/experimental/session/{sid}/wait"))
        .send()
        .await
        .unwrap();
    assert_eq!(settled.status(), 204);
    let after = status().await;
    assert_eq!(after["busy"], false);
    assert_eq!(after["local"], false);
    assert!(after["latestMessageID"].is_string());
    let history = json_of(
        server
            .get(&format!("/api/session/{sid}/message?order=desc&limit=1"))
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(after["latestMessageID"], history["data"][0]["id"]);
    assert_eq!(history["data"][0]["type"], "idle");

    // Undelivered input is absent from both the page and its revision.
    json_of(
        prompt(json!({"text":"Only queued","resume":false}))
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(status().await, after);
    sibling.kill().await.unwrap();
}

#[tokio::test]
async fn sessions_choose_a_sandbox_at_creation_and_change_its_preset_and_rules() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let created = post(
        &server,
        "/api/session",
        json!({"location":{"directory":server.directory},"sandbox":"off"}),
    )
    .await;
    let sid = created["data"]["id"].as_str().unwrap().to_owned();
    let state = json_of(
        server
            .get(&format!("/web/api/session/{sid}/sandbox"))
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(state["preset"], "off");
    assert_eq!(state["root"], true);
    let status = json_of(
        server
            .get(&format!("/web/api/session/{sid}/status"))
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(
        status,
        json!({"busy":false,"local":false,"latestMessageID":null})
    );

    for body in [
        json!({"location":{"directory":server.directory},"sandbox":"no-such-preset"}),
        json!({"location":{"directory":server.directory},"sandbox":42}),
        json!({"parentID":sid,"sandbox":"off"}),
    ] {
        let response = server.post("/api/session", &body).send().await.unwrap();
        assert_eq!(response.status(), 400, "{body}");
    }

    let changed = server
        .client
        .put(format!("{}/web/api/session/{sid}/sandbox", server.url))
        .json(&json!({"preset":"off"}))
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(changed, 200).await["preset"], "off");

    // Rules stay with the session; under "off" they are kept but inactive.
    let rules = json!([{"enabled":true,"add":{"fs.readable":["/usr"]}}]);
    let response = server
        .client
        .put(format!("{}/web/api/session/{sid}/sandbox", server.url))
        .json(&json!({"rules":rules}))
        .send()
        .await
        .unwrap();
    if cfg!(feature = "sandbox") {
        let state = json_of(response, 200).await;
        assert_eq!(state["rules"], rules);
        assert_eq!(state["summaries"], json!(["Read /usr"]));
        assert_eq!(state["off"], true);
        assert_eq!(state["jobs"], 0);
        assert_eq!(state["busy"], false);
    } else {
        assert_eq!(response.status(), 400, "rules need the sandbox feature");
    }
    let child = post(&server, "/api/session", json!({"parentID":sid})).await;
    let child = child["data"]["id"].as_str().unwrap();
    for body in [json!({"preset":"off"}), json!({"rules":[]})] {
        let refused = server
            .client
            .put(format!("{}/web/api/session/{child}/sandbox", server.url))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            refused.status(),
            400,
            "subagents use their parent's sandbox"
        );
    }
    let state = json_of(
        server
            .get(&format!("/web/api/session/{child}/sandbox"))
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(state["root"], false);
    assert_eq!(state["rootID"], sid.as_str());
}

#[tokio::test]
async fn settings_edit_project_configuration_and_reject_invalid_results() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({})).await;
    let file = server.directory.join("opencode.json");
    let patch = |set: Value| {
        server
            .client
            .patch(format!("{}/web/api/config", server.url))
            .json(&json!({"scope":"project","directory":server.directory,"set":set}))
            .send()
    };

    let saved = json_of(
        patch(json!({"small_model":"mock/test-model","compaction.prune":true}))
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(saved["effective"]["small_model"], "mock/test-model");
    assert_eq!(saved["effective"]["compaction"]["prune"], true);
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(written["compaction"], json!({"prune":true}));

    let before = std::fs::read_to_string(&file).unwrap();
    for set in [
        json!({"sandbox":"no-such-preset"}),
        json!({"sandbox":{"other":1}}),
    ] {
        assert_eq!(patch(set).await.unwrap().status(), 400);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            before,
            "invalid settings are rolled back"
        );
    }
    assert_eq!(
        patch(json!({"provider":{}})).await.unwrap().status(),
        400,
        "only form fields are editable"
    );

    // The restart warning shares the sandbox object with the preset name and
    // folds back to the short form when only the preset is left.
    json_of(patch(json!({"sandbox":"off"})).await.unwrap(), 200).await;
    let quiet = json_of(
        patch(json!({"sandbox.restart_warning":false}))
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(quiet["sandbox"]["restartWarning"], false);
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(
        written["sandbox"],
        json!({"preset":"off","restart_warning":false})
    );
    let loud = json_of(
        patch(json!({"sandbox.restart_warning":null}))
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(loud["sandbox"]["restartWarning"], true);
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(written["sandbox"], "off");

    std::fs::write(
        &file,
        "{\n  // a comment\n  \"small_model\": \"mock/test-model\"\n}\n",
    )
    .unwrap();
    assert_eq!(
        patch(json!({"model":"mock/test-model"}))
            .await
            .unwrap()
            .status(),
        409,
        "JSONC is not rewritten"
    );
    let snapshot = json_of(
        server
            .get(&format!(
                "/web/api/config?directory={}",
                query(&server.directory)
            ))
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(snapshot["files"]["project"]["editable"], false);
    assert_eq!(snapshot["effective"]["small_model"], "mock/test-model");

    // A commented opencode.jsonc beside a plain opencode.json: settings it
    // does not decide are still saved, to opencode.json.
    std::fs::write(&file, "{\"small_model\": \"mock/test-model\"}\n").unwrap();
    let jsonc = server.directory.join("opencode.jsonc");
    let commented = "{\n  // a comment\n  \"compaction\": {\"prune\": true}\n}\n";
    std::fs::write(&jsonc, commented).unwrap();
    let saved = json_of(
        patch(json!({"model":"mock/test-model"})).await.unwrap(),
        200,
    )
    .await;
    assert_eq!(saved["effective"]["model"], "mock/test-model");
    assert_eq!(
        saved["files"]["project"]["locked"],
        json!(["compaction.prune"])
    );
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(written["model"], "mock/test-model");
    assert_eq!(
        patch(json!({"compaction.prune":false}))
            .await
            .unwrap()
            .status(),
        409,
        "a setting the commented file decides is edited there"
    );
    assert_eq!(std::fs::read_to_string(&jsonc).unwrap(), commented);

    // A commented file that sets only the restart warning leaves the preset
    // to the form. It is saved in the object form, which merges with the
    // commented file's object instead of being replaced by it.
    let commented = "{\n  // a comment\n  \"sandbox\": {\"restart_warning\": false}\n}\n";
    std::fs::write(&jsonc, commented).unwrap();
    let saved = json_of(patch(json!({"sandbox":"read-only"})).await.unwrap(), 200).await;
    assert_eq!(
        saved["files"]["project"]["locked"],
        json!(["sandbox.restart_warning"])
    );
    assert_eq!(saved["sandbox"]["default"], "read-only", "{saved}");
    assert_eq!(saved["sandbox"]["restartWarning"], false);
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(written["sandbox"], json!({"preset":"read-only"}));
    assert_eq!(std::fs::read_to_string(&jsonc).unwrap(), commented);
    // An unrelated save keeps that object form, so the preset stays in effect.
    let saved = json_of(patch(json!({"compaction.auto":false})).await.unwrap(), 200).await;
    assert_eq!(saved["sandbox"]["default"], "read-only", "{saved}");
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(written["sandbox"], json!({"preset":"read-only"}));

    // When both files are plain JSON, settings from the earlier file are
    // visible and editable there, except when the later file overrides them.
    let overlay = r#"{"model":"mock/test-model"}"#;
    std::fs::write(&jsonc, overlay).unwrap();
    let edit_earlier = |set: Value| {
        server
            .client
            .patch(format!("{}/web/api/config", server.url))
            .json(&json!({"scope":"project","directory":server.directory,"file":"opencode.json","set":set}))
            .send()
    };
    let saved = json_of(
        edit_earlier(json!({"compaction.auto":null})).await.unwrap(),
        200,
    )
    .await;
    assert_eq!(saved["effective"]["compaction"]["auto"], true);
    assert_eq!(
        saved["files"]["project"]["earlier"]["locked"],
        json!(["model"])
    );
    assert_eq!(
        edit_earlier(json!({"model":null})).await.unwrap().status(),
        409
    );
    assert_eq!(std::fs::read_to_string(&jsonc).unwrap(), overlay);
}

#[tokio::test]
async fn web_quick_open_and_parity_assets_are_served_cleanly() {
    let provider = Provider::start(vec![]).await;
    let server = TestServer::start(&provider, json!({})).await;
    std::fs::create_dir_all(server.directory.join("src")).unwrap();
    std::fs::write(server.directory.join("src/widget.rs"), "pub struct Widget;").unwrap();

    // Quick-open find route shares password gate and searches files
    let anon = reqwest::get(format!(
        "{}/web/api/fs/find?root={}&query=widget",
        server.url,
        query(&server.directory)
    ))
    .await
    .unwrap();
    assert_eq!(anon.status(), 401);

    let found = json_of(
        server
            .get(&format!(
                "/web/api/fs/find?root={}&query=widget",
                query(&server.directory)
            ))
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(found["entries"][0]["relative"], "src/widget.rs");

    // Verify embedded assets include accessibility roles and parity controls
    let html = server.get("/").send().await.unwrap().text().await.unwrap();
    for marker in [
        r#"role="tab""#,
        r#"role="radio""#,
        r#"role="listbox""#,
        r#"id="attach-btn""#,
        r#"id="archived-toggle""#,
        r#"id="mcp-btn""#,
        r#"id="instructions""#,
        r#"id="move-session""#,
        r#"id="toggle-thinking""#,
        r#"id="toggle-tools""#,
        r#"id="theme-toggle""#,
        r#"id="skill-pick""#,
    ] {
        assert!(html.contains(marker), "index.html missing {marker}");
    }

    let js = server
        .get("/web/app.js")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for marker in [
        "/api/skill?",
        "/api/mcp?",
        "/context",
        "/instructions/entries",
        "/inbox/",
        "/move",
        "/web/api/fs/find?",
        "Open subagent",
    ] {
        assert!(js.contains(marker), "app.js missing {marker}");
    }
}
