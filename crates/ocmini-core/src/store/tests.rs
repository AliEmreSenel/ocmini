use super::{backend::RecordingBackend, sqlite::SqliteBackend, Store};
use crate::types::{MessageInfo, MessageTime, MessageWithParts, PromptRequest, Session};
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

fn message(session: &Session, id: &str, role: &str) -> MessageWithParts {
    MessageWithParts {
        info: MessageInfo {
            id: id.into(),
            session_id: session.id.clone(),
            role: role.into(),
            time: MessageTime {
                created: 123,
                completed: None,
            },
            ..Default::default()
        },
        parts: vec![
            json!({"id":format!("part_{id}"),"messageID":id,"sessionID":session.id,"type":"text","text":id}),
        ],
    }
}

#[test]
fn compiled_backend_owns_admission_paging_forks_and_recovery() {
    let root = crate::test_tempdir().unwrap();
    let path = root.path().join("history.db");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let store = Store::from_backend(RecordingBackend {
        inner: SqliteBackend::open(&path, "before-restart").unwrap(),
        calls: calls.clone(),
    });
    let session = Session::new("injected", "/work");
    store.create_session(&session).unwrap();
    store.v2_update(&session.id, &json!({"test":true})).unwrap();
    let user = message(&session, "msg_user", "user");
    let request = PromptRequest {
        message_id: Some(user.info.id.clone()),
        ..Default::default()
    };
    assert!(store.admit(&request, &user).unwrap());
    assert!(!store.admit(&request, &user).unwrap());
    // Pending admissions stay outside v2 history until execution starts.
    assert!(store
        .v2_page(&session.id, None, false, 1)
        .unwrap()
        .is_empty());
    assert_eq!(store.v2_inbox(&session.id).unwrap().len(), 1);
    assert_eq!(
        store.next_prompt(&session.id).unwrap().unwrap().message_id,
        request.message_id
    );
    let mut assistant = message(&session, "msg_assistant", "assistant");
    assistant.info.parent_id = Some(user.info.id.clone());
    store.add_message(&assistant).unwrap();
    let first = store.v2_page(&session.id, None, false, 1).unwrap();
    assert_eq!(first[0].1.info.id, user.info.id);
    let next = store
        .v2_page(&session.id, Some(first[0].0), false, 1)
        .unwrap();
    assert_eq!(next[0].1.info.id, assistant.info.id);
    let fork = store.try_fork(&session, Some(&assistant.info.id)).unwrap();
    let forked = store.messages(&fork.id).unwrap();
    assert_eq!(forked.len(), 1);
    assert_ne!(forked[0].info.id, user.info.id);
    assert_eq!(forked[0].parts[0]["sessionID"], fork.id);
    assert_eq!(
        store
            .context_messages(&session.id, &user.info.id)
            .unwrap()
            .len(),
        2
    );
    drop(store);

    let recovered = Store::from_backend(RecordingBackend {
        inner: SqliteBackend::open(&path, "after-restart").unwrap(),
        calls: calls.clone(),
    });
    crate::hooks::recover(recovered.backend()).unwrap();
    assert!(recovered
        .message(&session.id, &assistant.info.id)
        .unwrap()
        .unwrap()
        .info
        .time
        .completed
        .is_some());
    assert!(!recovered.is_pending_message(&user.info.id).unwrap());
    assert!(recovered.v2_state(&session.id).unwrap()["test"]
        .as_bool()
        .unwrap());
    let calls = calls.lock().unwrap();
    for operation in [
        "admit",
        "v2_page",
        "v2_inbox",
        "next_prompt",
        "add_message",
        "fork_history",
        "context_messages",
        "interrupted_turns",
        "apply_recovery",
    ] {
        assert!(
            calls.contains(&operation),
            "{operation} bypassed the injected backend"
        );
    }
}

#[test]
fn session_callbacks_and_filters_use_the_compiled_backend() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let store = Store::from_backend(RecordingBackend {
        inner: SqliteBackend::open(Path::new(":memory:"), "callbacks").unwrap(),
        calls: calls.clone(),
    });
    let session = Session::new("before", "/work");
    store.create_session(&session).unwrap();
    let title = String::from("after");
    let updated = store
        .mutate_session(&session.id, move |session| {
            session.title = title;
            Ok(true)
        })
        .unwrap()
        .unwrap();
    assert_eq!(updated.title, "after");
    let mut visited = 0;
    let selected = store
        .list_sessions_filtered(None, false, None, |session| {
            visited += 1;
            session.title == "after"
        })
        .unwrap();
    assert_eq!(visited, 1);
    assert_eq!(selected[0].id, updated.id);
    assert!(calls.lock().unwrap().contains(&"mutate_session"));
    assert!(calls.lock().unwrap().contains(&"list_sessions_filtered"));
}

#[test]
fn recovery_settles_a_crashed_v2_execution() {
    let root = crate::test_tempdir().unwrap();
    let path = root.path().join("history.db");
    let store = Store::from_backend(SqliteBackend::open(&path, "crashed").unwrap());
    let session = Session::new("v2", "/work");
    store.create_session(&session).unwrap();
    store.v2_update(&session.id, &json!({"busy": 10})).unwrap();
    store.claim(&session.id).unwrap();
    drop(store);
    // The crashed process's lease runs out without a release.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE owner SET lease_expires=0", [])
        .unwrap();
    let recovered = Store::from_backend(SqliteBackend::open(&path, "restarted").unwrap());
    crate::hooks::recover(recovered.backend()).unwrap();
    let state = recovered.v2_state(&session.id).unwrap();
    assert_eq!(state["outcome"], "interrupted");
    assert!(state["idle"].as_i64().unwrap() > 10);
    assert!(!recovered.is_busy(&session.id).unwrap());
    let history = recovered.v2_page(&session.id, None, false, 10).unwrap();
    assert!(history.iter().any(|(_, m)| {
        crate::v2::wire::message(m)
            .is_some_and(|v| v["type"] == "idle" && v["outcome"] == "interrupted")
    }));
    // A second recovery pass finds nothing left to settle.
    crate::hooks::recover(recovered.backend()).unwrap();
    assert_eq!(
        recovered
            .v2_page(&session.id, None, false, 10)
            .unwrap()
            .len(),
        history.len()
    );
}

#[test]
fn an_instance_that_lost_its_lease_cannot_settle_pending_input() {
    let root = crate::test_tempdir().unwrap();
    let path = root.path().join("history.db");
    let store = Store::from_backend(SqliteBackend::open(&path, "stalled").unwrap());
    let session = Session::new("leased", "/work");
    store.create_session(&session).unwrap();
    store.claim(&session.id).unwrap();
    let user = message(&session, "msg_waiting", "user");
    let request = PromptRequest {
        message_id: Some(user.info.id.clone()),
        ..Default::default()
    };
    assert!(store.admit(&request, &user).unwrap());
    // A successor takes the session over while this instance is stalled.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE owner SET instance_id='successor',lease_token='successor:lease',lease_expires=?1",
            [crate::types::now_ms() + 60_000],
        )
        .unwrap();
    assert!(store.cancel_pending(&session.id).is_err());
    assert!(store.pause_pending(&session.id).is_err());
    assert_eq!(store.v2_inbox(&session.id).unwrap().len(), 1);
}

#[test]
fn an_instance_that_lost_its_lease_cannot_take_queued_input() {
    let root = crate::test_tempdir().unwrap();
    let path = root.path().join("history.db");
    let store = Store::from_backend(SqliteBackend::open(&path, "stalled").unwrap());
    let session = Session::new("leased", "/work");
    store.create_session(&session).unwrap();
    store.claim(&session.id).unwrap();
    let user = message(&session, "msg_successors", "user");
    let request = PromptRequest {
        message_id: Some(user.info.id.clone()),
        ..Default::default()
    };
    assert!(store.admit(&request, &user).unwrap());
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE owner SET instance_id='successor',lease_token='successor:lease',lease_expires=?1",
            [crate::types::now_ms() + 60_000],
        )
        .unwrap();
    assert!(store.next_prompt(&session.id).is_err());
    assert_eq!(
        store.v2_inbox(&session.id).unwrap().len(),
        1,
        "still the successor's"
    );
}

#[test]
fn a_fork_keeps_the_order_in_which_inputs_were_delivered() {
    let root = crate::test_tempdir().unwrap();
    let store = Store::from_backend(
        SqliteBackend::open(&root.path().join("history.db"), "fork-order").unwrap(),
    );
    let session = Session::new("order", "/work");
    store.create_session(&session).unwrap();
    // The queued prompt is admitted first but delivered after a later answer.
    let mut queued = message(&session, "msg_queued", "user");
    queued.info.time.created = 100;
    let request = PromptRequest {
        message_id: Some(queued.info.id.clone()),
        ..Default::default()
    };
    assert!(store.admit(&request, &queued).unwrap());
    let mut steer = message(&session, "msg_steer", "user");
    steer.info.time.created = 200;
    store.add_message(&steer).unwrap();
    let mut answer = message(&session, "msg_answer", "assistant");
    answer.info.time.created = 300;
    answer.info.parent_id = Some(steer.info.id.clone());
    store.add_message(&answer).unwrap();
    assert_eq!(
        store.next_prompt(&session.id).unwrap().unwrap().message_id,
        request.message_id
    );
    let order = |sid: &str, through: &str| -> Vec<String> {
        store
            .context_messages(sid, through)
            .unwrap()
            .into_iter()
            .map(|m| m.parts[0]["text"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        order(&session.id, "msg_queued"),
        ["msg_steer", "msg_answer", "msg_queued"]
    );
    let fork = store.try_fork(&session, None).unwrap();
    let copied = store.messages(&fork.id).unwrap();
    let last = copied.last().unwrap().info.id.clone();
    assert_eq!(copied.last().unwrap().parts[0]["text"], "msg_queued");
    assert_eq!(
        order(&fork.id, &last),
        ["msg_steer", "msg_answer", "msg_queued"]
    );
}

#[test]
fn a_delete_fence_keeps_other_instances_out_of_the_tree_until_it_ends() {
    let root = crate::test_tempdir().unwrap();
    let path = root.path().join("history.db");
    let deleting = Store::from_backend(SqliteBackend::open(&path, "deleting").unwrap());
    let other = Store::from_backend(SqliteBackend::open(&path, "other").unwrap());
    let parent = Session::new("root", "/work");
    deleting.create_session(&parent).unwrap();
    let mut child = Session::new("child", "/work");
    child.parent_id = Some(parent.id.clone());
    deleting.create_session(&child).unwrap();
    // The child runs here; its drain holds the lease.
    deleting.claim(&child.id).unwrap();
    let ids = vec![parent.id.clone(), child.id.clone()];
    deleting.fence(&ids).unwrap();
    assert!(other.claim(&parent.id).is_err(), "no claim inside a fence");
    // Nor does the deleting instance start new work there: the delete would
    // cancel it, or be refused after cancelling the tree's queued input.
    assert!(deleting
        .claim(&parent.id)
        .unwrap_err()
        .contains("being deleted"));
    let user = message(&parent, "msg_blocked", "user");
    let request = PromptRequest {
        message_id: Some(user.info.id.clone()),
        ..Default::default()
    };
    assert!(
        other.admit(&request, &user).is_err(),
        "no admission inside a fence"
    );
    // Deferred input that claims nothing is refused here too.
    assert!(deleting
        .admit(&request, &user)
        .unwrap_err()
        .contains("being deleted"));
    // The tree takes no new member, from either instance.
    for store in [&deleting, &other] {
        let mut late = Session::new("late child", "/work");
        late.parent_id = Some(parent.id.clone());
        assert!(
            store.create_session(&late).is_err(),
            "no child joins a fence"
        );
    }
    // An overlapping delete cannot take, and so cannot end, this fence; the
    // delete holding it can renew it.
    assert!(deleting
        .fence(std::slice::from_ref(&child.id))
        .unwrap_err()
        .contains("being deleted"));
    deleting.renew_fence(&ids).unwrap();
    // The local drain finishing keeps the lease for the delete.
    deleting.release(&child.id);
    assert!(!deleting.is_busy(&child.id).unwrap());
    assert!(other.claim(&child.id).is_err());
    // Another instance cannot fence a tree this one holds.
    assert!(other.fence(&ids).is_err());
    deleting.unfence(&ids);
    other.claim(&parent.id).unwrap();
    other.claim(&child.id).unwrap();
    // A session another instance runs takes no child from here either.
    let mut late = Session::new("late child", "/work");
    late.parent_id = Some(parent.id.clone());
    assert!(deleting
        .create_session(&late)
        .unwrap_err()
        .contains("another instance"));
    other.create_session(&late).unwrap();
}

#[test]
fn a_child_cannot_be_saved_after_its_parent_is_deleted() {
    let root = crate::test_tempdir().unwrap();
    let path = root.path().join("history.db");
    let creating = Store::from_backend(SqliteBackend::open(&path, "creating").unwrap());
    let deleting = Store::from_backend(SqliteBackend::open(&path, "deleting").unwrap());
    let parent = Session::new("root", "/work");
    creating.create_session(&parent).unwrap();
    let mut child = Session::new("late child", "/work");
    child.parent_id = Some(parent.id.clone());
    let ids = std::slice::from_ref(&parent.id);
    deleting.fence(ids).unwrap();
    assert!(deleting.delete_session_checked(&parent.id, ids).unwrap());
    assert!(creating
        .create_session(&child)
        .unwrap_err()
        .contains("Parent session not found"));
    deleting.unfence(ids);
}

#[test]
fn a_fork_rechecks_source_availability_and_location() {
    let root = crate::test_tempdir().unwrap();
    let path = root.path().join("history.db");
    let forking = Store::from_backend(SqliteBackend::open(&path, "forking").unwrap());
    let other = Store::from_backend(SqliteBackend::open(&path, "other").unwrap());
    let source = Session::new("source", "/work");
    forking.create_session(&source).unwrap();

    // The fork retained this source before its hooks ran. A sibling may have
    // started a turn or deleted the source before the copy starts.
    other.claim(&source.id).unwrap();
    assert!(matches!(
        forking.try_fork(&source, None),
        Err(error) if error.kind == crate::types::FailureKind::Busy
    ));
    other.release(&source.id);
    other
        .mutate_session(&source.id, |session| {
            session.directory = "/moved".into();
            Ok(true)
        })
        .unwrap();
    assert!(matches!(
        forking.try_fork(&source, None),
        Err(error) if error.kind == crate::types::FailureKind::Busy && error.contains("directory changed")
    ));
    let ids = std::slice::from_ref(&source.id);
    other.fence(ids).unwrap();
    assert!(other.delete_session_checked(&source.id, ids).unwrap());
    other.unfence(ids);
    assert!(matches!(
        forking.try_fork(&source, None),
        Err(error) if error.kind == crate::types::FailureKind::NotFound
    ));
    assert!(forking.list_sessions(None).unwrap().is_empty());

    let mut replacement = Session::new("replacement", "/another");
    replacement.id.clone_from(&source.id);
    replacement.time.created = source.time.created + 1;
    other.create_session(&replacement).unwrap();
    assert!(matches!(
        forking.try_fork(&source, None),
        Err(error) if error.kind == crate::types::FailureKind::NotFound
    ));
    assert_eq!(forking.list_sessions(None).unwrap().len(), 1);
}

#[test]
fn a_deleted_id_cannot_be_recreated_locally_until_its_fence_ends() {
    let root = crate::test_tempdir().unwrap();
    let path = root.path().join("history.db");
    let deleting = Store::from_backend(SqliteBackend::open(&path, "deleting").unwrap());
    let other = Store::from_backend(SqliteBackend::open(&path, "other").unwrap());
    let session = Session::new("old", "/work");
    deleting.create_session(&session).unwrap();
    let ids = std::slice::from_ref(&session.id);
    deleting.fence(ids).unwrap();
    assert!(deleting.delete_session_checked(&session.id, ids).unwrap());

    // Local runners, effects and jobs are stopped after the rows disappear.
    let mut replacement = Session::new("new", "/another");
    replacement.id.clone_from(&session.id);
    assert!(deleting
        .create_session(&replacement)
        .unwrap_err()
        .contains("being deleted"));
    assert!(matches!(
        other.claim(&session.id),
        Err(error) if error.kind == crate::types::FailureKind::NotFound
    ));
    deleting.unfence(ids);
    deleting.create_session(&replacement).unwrap();
    deleting.claim(&replacement.id).unwrap();
    deleting.release(&replacement.id);
}

#[test]
fn aborting_undelivered_v2_input_does_not_add_it_to_history() {
    let store = Store::open(Path::new(":memory:"), "test").unwrap();
    let session = store.create_session_owned("test", "/work");
    for (id, v2) in [("msg_hook", true), ("msg_pending", true), ("msg_v1", false)] {
        let mut queued = message(&session, id, "user");
        let mut request = PromptRequest {
            message_id: Some(id.to_owned()),
            ..Default::default()
        };
        if v2 {
            let input = crate::v2::Input::default();
            queued
                .info
                .extra
                .insert("ocminiV2Input".into(), json!(input));
            request.v2 = Some(input);
        }
        assert!(store.admit(&request, &queued).unwrap());
    }
    store
        .settle_hook_turn(
            "msg_hook",
            &session.id,
            &Err("Aborted".into()),
            "cancelled",
            false,
            &[],
        )
        .unwrap();
    store.cancel_pending(&session.id).unwrap();

    let history = store.v2_page(&session.id, None, false, 10).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].1.info.id, "msg_v1");
    assert_eq!(history[0].1.parts[0]["ignored"], true);
    for id in ["msg_hook", "msg_pending"] {
        let message = store.message(&session.id, id).unwrap().unwrap();
        assert!(crate::v2::wire::message(&message).is_none());
        assert_eq!(message.parts[0]["ignored"], true);
    }
}
