use super::*;

const V2_HISTORY: &str = "FROM message m LEFT JOIN inbox i ON i.message_id=m.id AND i.started=0
    WHERE m.session_id=?1 AND i.message_id IS NULL
    AND coalesce(json_extract(m.json,'$.ocminiV2Cancelled'),0)=0
    AND coalesce(json_extract(m.json,'$.command'),'')!='__ocmini_compact'";

// The watcher only compares history heads once the session is idle. No parts
// or session configuration are loaded. The role check excludes legacy rows
// that v2's message projection skips.
static V2_HISTORY_STATUS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "SELECT busy, CASE WHEN NOT busy THEN (
        SELECT m.id {V2_HISTORY}
        AND (m.role IN ('user','assistant') OR json_type(m.json,'$.ocminiV2')='object'
             OR json_extract(m.json,'$.summary')=1 OR json_extract(m.json,'$.agent')='compaction')
        ORDER BY m.rowid DESC LIMIT 1
    ) END FROM session WHERE id=?1"
    )
});

impl SqliteBackend {
    pub fn v2_state(&self, sid: &str) -> Result<Value, OperationError> {
        self.with_read(|c| read_state(c, sid))
    }
    pub fn v2_enabled(&self, sid: &str) -> Result<bool, OperationError> {
        self.with_read(|c| {
            c.prepare_cached("SELECT EXISTS(SELECT 1 FROM v2_state WHERE session_id=?1)")?
                .query_row([sid], |r| r.get(0))
                .map_err(Into::into)
        })
    }
    pub fn v2_update(&self, sid: &str, patch: &Value) -> Result<Value, OperationError> {
        self.transaction(|tx| update_state(tx, sid, patch))
    }
    pub fn v2_sequence(
        &self,
        sid: &str,
        next: i64,
        end: i64,
        reserve: i64,
    ) -> Result<(i64, i64), OperationError> {
        if next > 0 && next <= end {
            let current: i64 = self.with_read(|c| {
                c.prepare_cached("SELECT seq FROM v2_state WHERE session_id=?1")?
                    .query_row([sid], |r| r.get(0))
                    .map_err(OperationError::from)
            })?;
            if current == end {
                return Ok((next, end));
            }
        }
        self.transaction(|tx| {
            let end: i64 = tx
                .prepare_cached("UPDATE v2_state SET seq=seq+?2 WHERE session_id=?1 RETURNING seq")?
                .query_row(params![sid, reserve], |r| r.get(0))?;
            Ok((end - reserve + 1, end))
        })
    }
    pub fn v2_inbox(&self, sid: &str) -> Result<Vec<Value>, OperationError> {
        self.with_read(|c| {
            let mut q=c.prepare("SELECT i.request,m.time_created FROM inbox i JOIN message m ON m.id=i.message_id WHERE i.session_id=?1 AND i.started=0 ORDER BY i.seq")?;
            let rows=q.query_map([sid],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?)))?;
            rows.map(|row| { let(raw,created)=row?; let request:PromptRequest=serde_json::from_str(&raw).map_err(data_error)?; Ok(crate::v2::wire::inbox(sid,&request,created)) }).collect()
        })
    }
    pub fn v2_cancel_input(&self, sid: &str, id: &str) -> Result<(), OperationError> {
        self.transaction(|tx| {
            let changed=tx.execute("DELETE FROM inbox WHERE session_id=?1 AND message_id=?2 AND started=0",params![sid,id])?;
            if changed==0 { return Err(OperationError::not_found("Pending inbox item not found")); }
            tx.execute("UPDATE message SET json=json_set(json,'$.ocminiV2Cancelled',json('true')) WHERE id=?1",[id])?;
            tx.execute("UPDATE hook_turn SET state='done',reason='cancelled' WHERE message_id=?1",[id])?;
            Ok(())
        })
    }
    pub fn v2_update_inbox_delivery(
        &self,
        sid: &str,
        id: &str,
        delivery: &str,
    ) -> Result<bool, OperationError> {
        self.transaction(|tx| {
            let changed = tx.execute(
                "UPDATE inbox SET request=json_set(request,'$.v2.delivery',?3) WHERE session_id=?1 AND message_id=?2 AND started=0",
                params![sid, id, delivery],
            )?;
            if changed > 0 {
                tx.execute(
                    "UPDATE message SET json=json_set(json,'$.ocminiV2Input.delivery',?2) WHERE session_id=?1 AND id=?3",
                    params![sid, delivery, id],
                )?;
            }
            Ok(changed > 0)
        })
    }
    pub fn has_steering(&self, sid: &str) -> Result<bool, OperationError> {
        self.with_read(|c| c.query_row("SELECT EXISTS(SELECT 1 FROM inbox WHERE session_id=?1 AND started=0 AND coalesce(json_extract(request,'$.v2.delivery'),'steer')='steer')",[sid],|r|r.get(0)).map_err(Into::into))
    }
    pub fn commit_transition(
        &self,
        sid: &str,
        patch: &Value,
        message: &MessageWithParts,
    ) -> Result<(), OperationError> {
        self.transaction(|tx| {
            self.check_claim(tx, sid)?;
            update_state(tx, sid, patch)?;
            save_message(tx, message)
        })
    }
    pub fn v2_revert(&self, sid: &str, boundary: Option<&str>) -> Result<(), OperationError> {
        self.transaction(|tx| {
            self.check_claim(tx, sid)?;
            revert_history(tx, sid, boundary, None)
        })
    }
    /// Relocates the session and records the transition in its history in
    /// one commit.
    pub fn v2_move(
        &self,
        sid: &str,
        directory: &str,
        record: &MessageWithParts,
    ) -> Result<(), OperationError> {
        self.transaction(|tx| {
            self.check_claim(tx, sid)?;
            super::mutate_session_tx(tx, sid, |session| {
                session.directory = directory.into();
                session.path = directory.into();
                Ok(true)
            })?
            .ok_or_else(|| OperationError::not_found("Session not found"))?;
            save_message(tx, record)
        })?;
        self.scopes.lock().unwrap().remove(sid);
        Ok(())
    }
    pub fn v2_instructions(&self, sid: &str) -> Result<String, OperationError> {
        let state = self.v2_state(sid)?;
        Ok(state["instructions"]
            .as_object()
            .map(|entries| {
                entries
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "\n\n[Instruction: {k}]\n{}",
                            v.as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| v.to_string())
                        )
                    })
                    .collect::<String>()
            })
            .unwrap_or_default())
    }
    pub fn v2_history_status(
        &self,
        sid: &str,
    ) -> Result<Option<(bool, Option<String>)>, OperationError> {
        self.with_read(|c| {
            c.prepare_cached(&V2_HISTORY_STATUS)?
                .query_row([sid], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()
                .map_err(Into::into)
        })
    }

    pub fn v2_page(
        &self,
        sid: &str,
        after: Option<i64>,
        descending: bool,
        limit: usize,
    ) -> Result<Vec<(i64, MessageWithParts)>, OperationError> {
        self.v2_page_of(sid, after, descending, limit, None)
    }
    /// A page of public history. With `kind`, only rows of that record type
    /// get their parts: the others are returned as headers, so a filtered
    /// read does not load the text, tool output and media it will discard.
    pub fn v2_page_of(
        &self,
        sid: &str,
        after: Option<i64>,
        descending: bool,
        limit: usize,
        kind: Option<&str>,
    ) -> Result<Vec<(i64, MessageWithParts)>, OperationError> {
        self.with_read(|c| {
            let tx = c.unchecked_transaction()?;
            let direction = if descending { "DESC" } else { "ASC" };
            let after_clause = if after.is_some() {
                if descending {
                    "AND m.rowid < ?2"
                } else {
                    "AND m.rowid > ?2"
                }
            } else {
                "AND ?2 IS NULL"
            };
            let sql = format!(
                "SELECT m.rowid,m.id,m.json {V2_HISTORY} {after_clause} ORDER BY m.rowid {direction} LIMIT ?3"
            );
            let mut q = tx.prepare(&sql)?;
            let rows = q.query_map(
                params![
                    sid,
                    after,
                    limit.saturating_add(1).min(i64::MAX as usize) as i64
                ],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )?;
            let mut seqs = Vec::new();
            let mut ids = Vec::new();
            let mut messages = Vec::new();
            for row in rows {
                let (seq, id, raw) = row?;
                seqs.push(seq);
                ids.push(id);
                messages.push(MessageWithParts {
                    info: serde_json::from_str(&raw).map_err(data_error)?,
                    parts: Vec::new(),
                });
            }
            drop(q);
            match kind {
                None => attach_parts(&tx, sid, &ids, &mut messages)?,
                Some(kind) => {
                    let wanted: Vec<usize> = (0..messages.len())
                        .filter(|&n| crate::v2::wire::message_type(&messages[n].info) == Some(kind))
                        .collect();
                    let ids: Vec<String> = wanted.iter().map(|&n| ids[n].clone()).collect();
                    let mut selected: Vec<MessageWithParts> = wanted
                        .iter()
                        .map(|&n| MessageWithParts {
                            info: messages[n].info.clone(),
                            parts: Vec::new(),
                        })
                        .collect();
                    attach_parts(&tx, sid, &ids, &mut selected)?;
                    for (n, message) in wanted.into_iter().zip(selected) {
                        messages[n].parts = message.parts;
                    }
                }
            }
            tx.commit()?;
            Ok(seqs.into_iter().zip(messages).collect())
        })
    }
}

impl SqliteBackend {
    pub fn v2_instruction(
        &self,
        sid: &str,
        key: &str,
        value: Option<&Value>,
    ) -> Result<(), OperationError> {
        self.transaction(|tx| {
            let raw: String = tx
                .query_row(
                    "SELECT json FROM v2_state WHERE session_id=?1",
                    [sid],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| OperationError::not_found("Session not found"))?;
            let mut state: Value = serde_json::from_str(&raw).map_err(data_error)?;
            if !state["instructions"].is_object() {
                state["instructions"] = json!({});
            }
            let entries = state["instructions"]
                .as_object_mut()
                .expect("instruction map");
            if let Some(value) = value {
                entries.insert(key.into(), value.clone());
            } else {
                entries.remove(key);
            }
            tx.execute(
                "UPDATE v2_state SET json=?2 WHERE session_id=?1",
                params![sid, state.to_string()],
            )?;
            Ok(())
        })
    }
}

impl SqliteBackend {
    pub fn v2_sessions_page(
        &self,
        filter: &crate::v2::list::Filter,
        cursor: Option<&crate::v2::list::Cursor>,
        limit: usize,
    ) -> Result<Vec<(Session, Value)>, OperationError> {
        self.with_read(|c| {
            let ascending = filter.ascending ^ cursor.is_some_and(|c| c.previous);
            let (order, compare) = if ascending {
                ("ASC", ">")
            } else {
                ("DESC", "<")
            };
            let search = filter
                .search
                .as_deref()
                .map(crate::v2::list::title_pattern);
            let dir_predicate = if filter.directory.is_some() {
                "s.directory=?1"
            } else {
                "?1 IS NULL"
            };
            let cursor_predicate = if cursor.is_some() {
                format!("(s.time_updated,s.id) {compare} (?6,?7)")
            } else {
                "(?6 IS NULL AND ?7 IS NULL)".into()
            };
            let sql = format!(
                "SELECT s.json,coalesce(v.json,'{{}}') FROM session s LEFT JOIN v2_state v ON v.session_id=s.id WHERE {dir_predicate} AND (?2 IS NULL OR s.json->>'$.projectID'=?2) AND (?3 IS NULL OR s.json->>'$.title' GLOB ?3) AND (?4 IS NULL OR CASE WHEN ?4='null' THEN s.parent_id IS NULL ELSE s.parent_id=?4 END) AND (?5 IS NULL OR (s.json->>'$.time.archived' IS NOT NULL)=?5) AND {cursor_predicate} ORDER BY s.time_updated {order},s.id {order} LIMIT ?8"
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(
                params![
                    filter.directory,
                    filter.project,
                    search,
                    filter.parent,
                    filter.archived,
                    cursor.map(|c| c.time),
                    cursor.map(|c| c.id.as_str()),
                    limit.saturating_add(1).min(i64::MAX as usize) as i64
                ],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?;
            rows.map(|row| {
                let (session, state) = row?;
                Ok((
                    serde_json::from_str(&session).map_err(data_error)?,
                    serde_json::from_str(&state).map_err(data_error)?,
                ))
            })
            .collect()
        })
    }
}

/// Deletes the history from `boundary` onward, except the `keep` message, and
/// clears the staged revert. Prompt admission calls this inside its own
/// transaction, keeping the prompt it has just stored.
pub(super) fn revert_history(
    tx: &Connection,
    sid: &str,
    boundary: Option<&str>,
    keep: Option<&str>,
) -> Result<(), OperationError> {
    if let Some(id) = boundary {
        let row: i64 = tx
            .query_row(
                "SELECT rowid FROM message WHERE session_id=?1 AND id=?2",
                params![sid, id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| OperationError::not_found("Revert message not found"))?;
        // Pending input is not history yet: it survives the rewind and is
        // delivered after it, at its own delivery position.
        tx.execute(
            "DELETE FROM message WHERE session_id=?1 AND rowid>=?2 AND (?3 IS NULL OR id<>?3) AND id NOT IN (SELECT message_id FROM inbox WHERE session_id=?1 AND started=0)",
            params![sid, row, keep],
        )?;
        for table in [
            "inbox",
            "hook_turn",
            "hook_admission",
            "hook_pending_events",
        ] {
            tx.execute(&format!("DELETE FROM {table} WHERE session_id=?1 AND message_id NOT IN(SELECT id FROM message WHERE session_id=?1)"),[sid])?;
        }
    }
    tx.execute(
        "UPDATE v2_state SET json=json_remove(json,'$.revert') WHERE session_id=?1",
        [sid],
    )?;
    Ok(())
}

pub(super) fn update_state(
    tx: &rusqlite::Transaction<'_>,
    sid: &str,
    patch: &Value,
) -> Result<Value, OperationError> {
    let mut state = read_state(tx, sid)?;
    for (key, value) in patch.as_object().ok_or("Invalid session state")? {
        state[key] = value.clone();
    }
    if tx.execute("INSERT INTO v2_state(session_id,json) SELECT ?1,?2 FROM session WHERE id=?1 ON CONFLICT(session_id) DO UPDATE SET json=excluded.json",params![sid,state.to_string()])? == 0 { return Err(OperationError::not_found("Session not found")); }
    Ok(state)
}

pub(super) fn read_state(connection: &Connection, sid: &str) -> Result<Value, OperationError> {
    let raw: Option<String> = connection
        .query_row(
            "SELECT json FROM v2_state WHERE session_id=?1",
            [sid],
            |r| r.get(0),
        )
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(data_error))
        .transpose()
        .map(|v| v.unwrap_or_else(|| json!({})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_title_search_folds_unicode_and_preserves_wildcards() {
        let store = SqliteBackend::open(Path::new(":memory:"), "search").unwrap();
        let cyrillic = Session::new("Тестова сесия", "/tmp");
        let accented = Session::new("CAFÉ [Draft]", "/tmp");
        for session in [&cyrillic, &accented] {
            store.create_session(session).unwrap();
        }
        for (search, expected) in [
            ("тест%сия", cyrillic.id.as_str()),
            ("caf_", accented.id.as_str()),
            ("café [draft]", accented.id.as_str()),
        ] {
            let filter = crate::v2::list::Filter {
                search: Some(search.into()),
                ..Default::default()
            };
            let rows = store.v2_sessions_page(&filter, None, 10).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].0.id, expected);
        }
        for search in ["*", "?"] {
            let filter = crate::v2::list::Filter {
                search: Some(search.into()),
                ..Default::default()
            };
            assert!(store
                .v2_sessions_page(&filter, None, 10)
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn sequence_ranges_reuse_reads_and_recover_after_sibling_writes_and_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.db");
        let store = SqliteBackend::open(&path, "first").unwrap();
        let s = Session::new("Sequences", "/tmp");
        store.create_session(&s).unwrap();
        store.v2_update(&s.id, &json!({})).unwrap();
        let (first, end) = store.v2_sequence(&s.id, 0, 0, 4096).unwrap();
        assert_eq!(first, 1);
        let before = store.conn.lock().unwrap().total_changes();
        for next in 2..100 {
            assert_eq!(
                store.v2_sequence(&s.id, next, end, 4096).unwrap(),
                (next, end)
            );
        }
        assert_eq!(
            store.conn.lock().unwrap().total_changes(),
            before,
            "cached IDs must not write SQLite"
        );
        let sibling = SqliteBackend::open(&path, "sibling").unwrap();
        let (other, _) = sibling.v2_sequence(&s.id, 0, 0, 1).unwrap();
        assert!(other > end);
        let (next, new_end) = store.v2_sequence(&s.id, 100, end, 4096).unwrap();
        assert!(
            next > other,
            "another writer invalidates previously reserved IDs"
        );
        drop(store);
        let reopened = SqliteBackend::open(&path, "restarted").unwrap();
        assert!(reopened.v2_sequence(&s.id, 0, 0, 1).unwrap().0 > new_end);
        let (first, end) = reopened.v2_sequence(&s.id, 0, 0, 2).unwrap();
        assert_eq!(
            reopened.v2_sequence(&s.id, first + 1, end, 2).unwrap().0,
            end
        );
        assert!(
            reopened.v2_sequence(&s.id, end + 1, end, 2).unwrap().0 > end,
            "range exhaustion must allocate, never drop work"
        );
    }

    #[test]
    fn v2_paging_queries_use_indexes_without_temp_sort_and_batch_parts() {
        let store = SqliteBackend::open(Path::new(":memory:"), "plan").unwrap();
        let s = Session::new("Indexed", "/tmp/work");
        store.create_session(&s).unwrap();
        for i in 0..4 {
            let id = format!("msg_{i}");
            store
                .add_message(&MessageWithParts {
                    info: crate::types::MessageInfo {
                        id: id.clone(),
                        session_id: s.id.clone(),
                        role: "user".into(),
                        time: crate::types::MessageTime {
                            created: 100 + i,
                            completed: None,
                        },
                        ..Default::default()
                    },
                    parts: vec![
                        json!({"id":format!("p_{i}_a"),"messageID":id,"sessionID":s.id,"type":"text","text":format!("a{i}")}),
                        json!({"id":format!("p_{i}_b"),"messageID":id,"sessionID":s.id,"type":"text","text":format!("b{i}")}),
                    ],
                })
                .unwrap();
        }
        let first = store.v2_page(&s.id, None, true, 2).unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(first[0].1.info.id, "msg_3");
        assert_eq!(first[0].1.parts.len(), 2);
        assert_eq!(first[0].1.parts[0]["text"], "a3");
        assert_eq!(first[0].1.parts[1]["text"], "b3");
        let next = store.v2_page(&s.id, Some(first[1].0), true, 2).unwrap();
        assert_eq!(next.len(), 2);
        assert_eq!(next[0].1.info.id, "msg_1");
        assert_eq!(next[1].1.info.id, "msg_0");

        let conn = store.conn.lock().unwrap();
        let explain = |sql: &str| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>()
                .join(" | ")
        };
        let page_plan = explain("SELECT m.rowid,m.id,m.json FROM message m LEFT JOIN inbox i ON i.message_id=m.id AND i.started=0 WHERE m.session_id='s' AND i.message_id IS NULL AND m.rowid < 10 ORDER BY m.rowid DESC LIMIT 5");
        assert!(
            page_plan.contains("msg_sid_rowid") && !page_plan.contains("TEMP B-TREE"),
            "v2_page plan: {page_plan}"
        );
        let watch_plan = explain(&V2_HISTORY_STATUS.replace("?1", "'s'"));
        assert!(
            watch_plan.contains("msg_sid_rowid") && !watch_plan.contains("TEMP B-TREE"),
            "history watcher plan: {watch_plan}"
        );
        let dir_plan = explain("SELECT s.json,coalesce(v.json,'{}') FROM session s LEFT JOIN v2_state v ON v.session_id=s.id WHERE s.directory='/tmp' AND (s.time_updated,s.id) < (100,'z') ORDER BY s.time_updated DESC,s.id DESC LIMIT 10");
        assert!(
            dir_plan.contains("session_directory_updated_id") && !dir_plan.contains("TEMP B-TREE"),
            "directory session page plan: {dir_plan}"
        );
        let all_plan = explain("SELECT s.json,coalesce(v.json,'{}') FROM session s LEFT JOIN v2_state v ON v.session_id=s.id WHERE NULL IS NULL ORDER BY s.time_updated DESC,s.id DESC LIMIT 10");
        assert!(
            all_plan.contains("session_updated_id") && !all_plan.contains("TEMP B-TREE"),
            "all sessions page plan: {all_plan}"
        );
    }
}
