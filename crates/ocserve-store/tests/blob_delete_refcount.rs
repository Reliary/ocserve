//! `WriteOp::BlobDelete` must tombstone a live blob and remove the shared
//! content object only when no other live metadata row or msg_part references
//! the sha. This guards the reference-count invariant on the writer path.

use ocserve_store::writer::{Capture, WriteOp, Writer};
use serde_json::json;

fn seed(w: &Writer, id: &str, sha: &str) {
    w.write(vec![WriteOp::Sql {
        sql: "INSERT INTO blob_object (sha, byte_len, chunk_cnt, codec, created_at) \
              VALUES (?1, 4, 1, 0, 1) ON CONFLICT(sha) DO NOTHING"
            .into(),
        params: vec![json!(sha)],
    }])
    .unwrap();
    w.write(vec![WriteOp::Sql {
        sql: "INSERT INTO blob_meta (id, sha, session_id, mime, bytes, name, metadata, \
              time_created, time_updated, deleted_at) \
              VALUES (?1, ?2, NULL, 'text/plain', 4, NULL, NULL, 1, 1, NULL)"
            .into(),
        params: vec![json!(id), json!(sha)],
    }])
    .unwrap();
}

#[test]
fn blob_delete_keeps_object_while_another_meta_row_references_sha() {
    let d = tempfile::tempdir().unwrap();
    let w = Writer::spawn(ocserve_store::writer::db_path(d.path())).unwrap();
    let sha = "a".repeat(64);
    seed(&w, "blob_one", &sha);
    seed(&w, "blob_two", &sha);
    let first = w
        .write_capture(vec![WriteOp::BlobDelete {
            id: "blob_one".into(),
            now: 2,
        }])
        .unwrap();
    assert_eq!(first.captured, vec![1], "still referenced by second row");
    let obj: i64 = w
        .write_capture(vec![WriteOp::SqlReturning {
            sql: "SELECT count(*) FROM blob_object WHERE sha = ?1".into(),
            params: vec![json!(sha)],
            capture: Capture::FirstColumnI64,
        }])
        .unwrap()
        .captured[0];
    assert_eq!(obj, 1);
    let second = w
        .write_capture(vec![WriteOp::BlobDelete {
            id: "blob_two".into(),
            now: 3,
        }])
        .unwrap();
    assert_eq!(second.captured, vec![2], "last owner removes object row");
}

#[test]
fn blob_delete_keeps_object_while_msg_part_references_sha() {
    let d = tempfile::tempdir().unwrap();
    let w = Writer::spawn(ocserve_store::writer::db_path(d.path())).unwrap();
    let sha = "b".repeat(64);
    seed(&w, "blob_one", &sha);
    w.write(vec![
        WriteOp::Sql {
            sql: "INSERT INTO session (id, title, time_created, time_updated) \
                  VALUES ('ses_ref', 't', 1, 1)"
                .into(),
            params: vec![],
        },
        WriteOp::Sql {
            sql: "INSERT INTO msg (id, session_id, seq, role, info, time_created) \
                  VALUES ('msg_ref', 'ses_ref', 1, 'user', '{}', 1)"
                .into(),
            params: vec![],
        },
        WriteOp::Sql {
            sql: "INSERT INTO msg_part (id, message_id, session_id, seq, type, byte_len, inline, blob_sha) \
                  VALUES ('prt_ref', 'msg_ref', 'ses_ref', 1, 'text', 4, NULL, ?1)"
                .into(),
            params: vec![json!(sha)],
        },
    ])
    .unwrap();
    let out = w
        .write_capture(vec![WriteOp::BlobDelete {
            id: "blob_one".into(),
            now: 2,
        }])
        .unwrap();
    assert_eq!(
        out.captured,
        vec![1],
        "msg_part still references the content"
    );
    let obj: i64 = w
        .write_capture(vec![WriteOp::SqlReturning {
            sql: "SELECT count(*) FROM blob_object WHERE sha = ?1".into(),
            params: vec![json!(sha)],
            capture: Capture::FirstColumnI64,
        }])
        .unwrap()
        .captured[0];
    assert_eq!(obj, 1);
}

#[test]
fn automation_cas_requires_matching_revision_and_time() {
    use ocserve_store::writer::Writer;
    let d = tempfile::tempdir().unwrap();
    let w = Writer::spawn(ocserve_store::writer::db_path(d.path())).unwrap();
    w.write(vec![ocserve_store::writer::WriteOp::Sql {
        sql: "INSERT INTO session (id, title, time_created, time_updated) VALUES ('ses_a','t',1,1)"
            .into(),
        params: vec![],
    }])
    .unwrap();
    fn row(name: &str, run: i64, updated: i64) -> serde_json::Value {
        serde_json::json!({
            "id": "aut_a", "name": name, "project_id": "global", "session_id": "ses_a",
            "directory": "/tmp", "trigger": {"type":"every","every":"1 hour"},
            "tz": "UTC", "action": {"type":"prompt","prompt":"p"},
            "expires_at": null, "timeout": null, "state": null,
            "status": "active", "next_due_ms": null, "run_count": run,
            "remaining_runs": null, "last_run_at": null, "last_outcome": null,
            "last_output": null, "running": false, "time_created": 1, "time_updated": updated,
        })
    }
    let insert = |r: &serde_json::Value| {
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "INSERT OR REPLACE INTO automation (id, name, project_id, session_id, directory, trigger_json, tz, action_json, expires_at, timeout, state_json, status, next_due_ms, run_count, remaining_runs, last_run_at, last_outcome, last_output, running, time_created, time_updated) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)".into(),
            params: vec![
                r["id"].clone(), r["name"].clone(), r["project_id"].clone(), r["session_id"].clone(),
                r["directory"].clone(), r["trigger"].to_string().into(), r["tz"].clone(),
                r["action"].to_string().into(), r["expires_at"].clone(), r["timeout"].clone(),
                serde_json::Value::Null, r["status"].clone(), r["next_due_ms"].clone(),
                r["run_count"].clone(), r["remaining_runs"].clone(), r["last_run_at"].clone(),
                r["last_outcome"].clone(), r["last_output"].clone(), r["running"].clone(),
                r["time_created"].clone(), r["time_updated"].clone(),
            ],
        }]
    };
    let initial = row("first", 1, 10);
    w.write(insert(&initial)).unwrap();
    // Matching run_count but stale time_updated must be refused (CAS).
    let stale = row("clobber", 1, 11);
    let ack = w
        .write_capture(vec![ocserve_store::writer::WriteOp::AutomationCas {
            id: "aut_a".into(),
            expected_run_count: 1,
            expected_time_updated: 99,
            row: stale.clone(),
        }])
        .unwrap();
    assert_eq!(ack.captured, vec![0], "stale time_updated CAS is a no-op");
    let ack = w
        .write_capture(vec![ocserve_store::writer::WriteOp::AutomationCas {
            id: "aut_a".into(),
            expected_run_count: 1,
            expected_time_updated: 10,
            row: row("ok", 2, 11),
        }])
        .unwrap();
    assert_eq!(ack.captured, vec![1], "matching run_count+time applies");
    let r = ocserve_store::pragma::open_reader(&ocserve_store::writer::db_path(d.path())).unwrap();
    let (name, run): (String, i64) = r
        .query_row(
            "SELECT name, run_count FROM automation WHERE id='aut_a'",
            [],
            |x| Ok((x.get(0)?, x.get(1)?)),
        )
        .unwrap();
    assert_eq!((name.as_str(), run), ("ok", 2));
    let _ = stale;
}
