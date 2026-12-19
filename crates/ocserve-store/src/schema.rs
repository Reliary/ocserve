//! Schema: STRICT tables, fixed-size metadata only, user_version gate.
//! Payloads never live here — they live in the blob store (STORAGE.md §4).

use anyhow::{Context, Result, bail};
use rusqlite::Connection;

/// Bump when the schema changes; refuse to open mismatches with an actionable error
/// (reliary8/stria pattern: schema.rs user_version gate).
pub const SCHEMA_VERSION: i64 = 23;

const DDL: &str = "
-- session metadata (no payloads)
CREATE TABLE session (
    id            TEXT PRIMARY KEY,
    project_id    TEXT NOT NULL DEFAULT 'global',
    slug          TEXT NOT NULL DEFAULT '',
    directory     TEXT NOT NULL DEFAULT '',
    parent_id     TEXT,
    title         TEXT NOT NULL DEFAULT '',
    version       TEXT NOT NULL DEFAULT '1',
    -- NULL = not archived. Upstream filters archived=true|false on this.
    -- Kept nullable so omitting the filter (include both) is distinguishable.
    time_archived INTEGER,
    path          TEXT NOT NULL DEFAULT '',
    agent         TEXT,
    model         TEXT,
    cost          REAL NOT NULL DEFAULT 0,
    summary_additions INTEGER NOT NULL DEFAULT 0,
    summary_deletions INTEGER NOT NULL DEFAULT 0,
    summary_files     INTEGER NOT NULL DEFAULT 0,
    tokens_input  INTEGER NOT NULL DEFAULT 0,
    tokens_output INTEGER NOT NULL DEFAULT 0,
    tokens_reasoning INTEGER NOT NULL DEFAULT 0,
    tokens_cache_read INTEGER NOT NULL DEFAULT 0,
    tokens_cache_write INTEGER NOT NULL DEFAULT 0,
    time_created  INTEGER NOT NULL,
    time_updated  INTEGER NOT NULL,
    version_dirt  INTEGER NOT NULL DEFAULT 0,
    permission    TEXT,
    subagent_rules TEXT,
    revert        TEXT
) STRICT;

CREATE INDEX idx_session_updated ON session(time_updated DESC);
CREATE INDEX idx_session_parent ON session(parent_id) WHERE parent_id IS NOT NULL;

-- messages: full wire info as JSON (small, ≤1KB typical); ordered by seq
CREATE TABLE msg (
    id          TEXT PRIMARY KEY,
    session_id  TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
    role        TEXT NOT NULL,
    seq         INTEGER NOT NULL,
    time_created INTEGER NOT NULL,
    info        TEXT NOT NULL
) STRICT;

CREATE INDEX idx_msg_session ON msg(session_id, seq);
CREATE INDEX idx_msg_page ON msg(session_id, time_created, id);

-- v20: the v2 message-list `type=` filter runs in SQL BEFORE the limit.
-- The column is derived, so every existing writer (insert_message, the
-- importer, fork) fills it without an extra parameter: role is the base,
-- and a user row marked `synthetic` is the `synthetic` type.
-- Adding a writer must not bypass this: it is computed, not bound.
ALTER TABLE msg ADD COLUMN v2_type TEXT
    GENERATED ALWAYS AS (
        CASE
            WHEN role = 'user' THEN
                CASE
                    WHEN json_valid(info) AND json_extract(info, '$.synthetic') = 1
                        THEN 'synthetic'
                    ELSE 'user'
                END
            ELSE role
        END
    ) VIRTUAL;
CREATE INDEX idx_msg_v2_type ON msg(session_id, v2_type, seq);

-- parts: small payloads inline (≤8KB per MEMORY §6), large → blob store
CREATE TABLE msg_part (
    id          TEXT PRIMARY KEY,
    message_id  TEXT NOT NULL REFERENCES msg(id) ON DELETE CASCADE,
    session_id  TEXT NOT NULL,
    seq         INTEGER NOT NULL,
    type        TEXT NOT NULL,
    byte_len    INTEGER NOT NULL,
    inline      TEXT,
    blob_sha    TEXT
) STRICT;

CREATE INDEX idx_part_msg ON msg_part(message_id, seq);
CREATE INDEX idx_part_session ON msg_part(session_id, seq);
CREATE INDEX idx_part_blob_sha ON msg_part(blob_sha) WHERE blob_sha IS NOT NULL;

-- bounded event ring (never RAM; never unbounded: PLAN §5)
CREATE TABLE event (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT,
    project_id  TEXT NOT NULL DEFAULT 'global',
    type        TEXT NOT NULL,
    payload     TEXT NOT NULL,
    time_created INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_event_session ON event(session_id, seq);
CREATE INDEX idx_event_time ON event(time_created);

-- permission decisions (per project+action+resource, S8)
CREATE TABLE permission (
    project_id  TEXT NOT NULL,
    action      TEXT NOT NULL,
    resource    TEXT NOT NULL,
    decision    TEXT NOT NULL,
    time_created INTEGER NOT NULL,
    PRIMARY KEY (project_id, action, resource)
) STRICT;

-- todos
CREATE TABLE todo (
    id          TEXT PRIMARY KEY,
    session_id  TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
    content     TEXT NOT NULL,
    status      TEXT NOT NULL,
    priority    TEXT,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_todo_session ON todo(session_id);

-- FTS5 external-content projection, MAIN DB only (STORAGE.md §1 — ATTACH impossible)
-- v2 inbox + instruction state (V2-PLAN.md P2, schema v13). Additive tables
-- only — the hot-path tables above are byte-stable. `session_inbox` holds
-- ONLY unconsumed work (deliver deletes the row in the same txn that inserts
-- the visible message, so the table is small by construction — no prune loop).
-- `instruction_*` mirrors upstream's content-addressed delta store.
CREATE TABLE session_inbox (
    id           TEXT PRIMARY KEY,
    session_id   TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
    type         TEXT NOT NULL,
    payload      TEXT NOT NULL,
    delivery     TEXT NOT NULL DEFAULT 'steer',
    enqueued_seq INTEGER NOT NULL,
    time_created INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_inbox_session ON session_inbox(session_id, delivery, enqueued_seq);
CREATE UNIQUE INDEX idx_inbox_seq ON session_inbox(session_id, enqueued_seq);

CREATE TABLE instruction_blob (
    hash  TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

CREATE TABLE instruction_state (
    session_id     TEXT PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
    epoch_start    INTEGER NOT NULL DEFAULT 0,
    through_seq    INTEGER NOT NULL DEFAULT 0,
    initial_values TEXT NOT NULL DEFAULT '{}',
    current_values TEXT NOT NULL DEFAULT '{}'
) STRICT;

CREATE TABLE instruction_entry (
    session_id   TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
    key          TEXT NOT NULL,
    value        TEXT NOT NULL,
    removed      INTEGER NOT NULL DEFAULT 0,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL,
    PRIMARY KEY (session_id, key)
) STRICT;

-- v2 execution claims (V2-PLAN.md P3): restart-recovery markers, own table
-- (never the instruction journal). Pending-only by release discipline.
CREATE TABLE execution_claim (
    session_id      TEXT PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
    claimed_ms      INTEGER NOT NULL,
    resume_attempts INTEGER NOT NULL DEFAULT 0
) STRICT;

-- v2 forms (V2-PLAN.md P4, L3-lite): persistent ask rendezvous. State is
-- pending/answered/cancelled; the answer JSON rides the row so reconnect
-- (`log?after` replay) sees settled forms. Waiters live in the gate
-- (ocserve-core::form), not here — the table is state, not a queue.
CREATE TABLE form (
    id           TEXT PRIMARY KEY,
    session_id   TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
    title        TEXT NOT NULL DEFAULT '',
    metadata     TEXT NOT NULL DEFAULT '{}',
    fields       TEXT NOT NULL DEFAULT '[]',
    state        TEXT NOT NULL DEFAULT 'pending',
    answer       TEXT,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_form_session ON form(session_id, time_created);

-- Project-level saved permissions ('always' with a scope that outlives the
-- session). Upstream `PermissionTable` (permission/saved.ts); the unique index
-- is what turns an edit into ConflictError rather than a duplicate row.
CREATE TABLE permission_saved (
    id             TEXT PRIMARY KEY,
    project_id     TEXT NOT NULL,
    action         TEXT NOT NULL,
    resource       TEXT NOT NULL,
    time_created   INTEGER NOT NULL,
    time_updated   INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX idx_permission_saved_unique
    ON permission_saved(project_id, action, resource);
CREATE INDEX idx_permission_saved_project ON permission_saved(project_id);

-- v2 credentials (gap closure): upstream `credential` table shape
-- (verified live against 2.0.28: id/integration_id/label/value/active +
-- created/updated; connector_id/method_id ride along nullable for OAuth
-- flows). Values echo on GET (upstream parity — authenticated loopback /
-- tailnet clients only, same threat model). File-level protection is the
-- 600 DB mode (pragma::open_writer restricts on every open).
CREATE TABLE credential (
    id             TEXT PRIMARY KEY,
    integration_id TEXT,
    label          TEXT NOT NULL,
    value          TEXT NOT NULL,
    connector_id   TEXT,
    method_id      TEXT,
    active         INTEGER,
    time_created   INTEGER NOT NULL,
    time_updated   INTEGER NOT NULL
) STRICT;

-- Session environment variables (gap closure, D-ENV): per-session string
-- map replaced wholesale by PUT (REST replace semantics). Read once per
-- turn and injected into tool subprocess env (bash). Never sent to the
-- provider (no prompt-text contamination — the capdiff bytes axis stays
-- clean by construction).
CREATE TABLE session_environment (
    session_id   TEXT PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
    variables    TEXT NOT NULL DEFAULT '{}',
    time_updated INTEGER NOT NULL
) STRICT;
CREATE TABLE session_goal (
    session_id  TEXT PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
    id          TEXT NOT NULL,
    objective   TEXT NOT NULL,
    status      TEXT NOT NULL,
    reason      TEXT,
    rounds      INTEGER NOT NULL DEFAULT 0,
    max_rounds  INTEGER NOT NULL DEFAULT 50,
    stalls      INTEGER,
    boot        TEXT NOT NULL,
    updated_at  INTEGER NOT NULL
) STRICT;
CREATE INDEX idx_goal_status ON session_goal(status);
-- v22: automation replaces schedule (2.6.3 deleted /api/experimental/schedule).
CREATE TABLE automation (
    id             TEXT PRIMARY KEY,
    name           TEXT NOT NULL,
    project_id     TEXT NOT NULL DEFAULT 'global',
    session_id     TEXT REFERENCES session(id) ON DELETE CASCADE,
    directory      TEXT NOT NULL DEFAULT '',
    trigger_json   TEXT NOT NULL,
    tz             TEXT NOT NULL DEFAULT '',
    action_json    TEXT NOT NULL,
    expires_at     INTEGER,
    timeout        TEXT,
    state_json     TEXT,
    status         TEXT NOT NULL DEFAULT 'active',
    next_due_ms    INTEGER,
    run_count      INTEGER NOT NULL DEFAULT 0,
    remaining_runs INTEGER,
    last_run_at    INTEGER,
    last_outcome   TEXT,
    last_output    TEXT,
    running        INTEGER NOT NULL DEFAULT 0,
    time_created   INTEGER NOT NULL,
    time_updated   INTEGER NOT NULL
) STRICT;
CREATE INDEX idx_automation_due ON automation(status, next_due_ms);
CREATE INDEX idx_automation_session ON automation(session_id, time_created);

-- experimental blob metadata (the bytes live in BlobStore; blob_object is the
-- content store, blob_meta is the API's typed metadata).
CREATE TABLE blob_meta (
    id          TEXT PRIMARY KEY,
    sha         TEXT NOT NULL,
    session_id  TEXT,
    mime        TEXT NOT NULL,
    bytes       INTEGER NOT NULL,
    name        TEXT,
    metadata    TEXT,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL,
    deleted_at  INTEGER
) STRICT;
CREATE INDEX idx_blob_meta_session ON blob_meta(session_id, time_created);
CREATE INDEX idx_blob_meta_time ON blob_meta(time_created, id);
CREATE INDEX idx_blob_meta_sha ON blob_meta(sha) WHERE deleted_at IS NULL;

CREATE TABLE env_secret (
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL,
    value        TEXT NOT NULL,
    scope        TEXT NOT NULL,
    project_id   TEXT,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX idx_env_secret_key ON env_secret(name, scope, COALESCE(project_id, ''));

CREATE TABLE space (
    name         TEXT PRIMARY KEY,
    epoch        TEXT NOT NULL,
    revision     INTEGER NOT NULL DEFAULT 0,
    time_updated INTEGER NOT NULL
) STRICT;
CREATE TABLE space_entry (
    space    TEXT NOT NULL REFERENCES space(name) ON DELETE CASCADE,
    key      TEXT NOT NULL,
    value    TEXT NOT NULL,
    revision INTEGER NOT NULL,
    PRIMARY KEY (space, key)
) STRICT;
CREATE TABLE space_change (
    space    TEXT NOT NULL REFERENCES space(name) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    key      TEXT NOT NULL,
    value    TEXT,
    PRIMARY KEY (space, revision, key)
) STRICT;
CREATE INDEX idx_space_entry_rev ON space_entry(space, revision);

CREATE TABLE push_settings (
    id           INTEGER PRIMARY KEY CHECK (id = 1),
    paused       INTEGER NOT NULL DEFAULT 0,
    until        INTEGER,
    time_updated INTEGER NOT NULL
) STRICT;
CREATE TABLE push_device (
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL,
    platform     TEXT NOT NULL,
    callback_url TEXT NOT NULL,
    public_key   TEXT NOT NULL,
    server_public_key TEXT,
    server_key_pkcs8  TEXT,
    expires_at   INTEGER NOT NULL,
    settings_json TEXT NOT NULL DEFAULT '{\"default\":\"all\"}',
    paused       INTEGER NOT NULL DEFAULT 0,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL
) STRICT;
CREATE TABLE push_session_bell (
    session_id TEXT PRIMARY KEY,
    level      TEXT NOT NULL,
    until      INTEGER,
    time_updated INTEGER NOT NULL
) STRICT;
CREATE TABLE push_device_session_bell (
    device_id  TEXT NOT NULL REFERENCES push_device(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL,
    level      TEXT NOT NULL,
    until      INTEGER,
    time_updated INTEGER NOT NULL,
    PRIMARY KEY (device_id, session_id)
) STRICT;

CREATE TABLE machine (
    name         TEXT PRIMARY KEY,
    join_token   TEXT NOT NULL,
    reach_json   TEXT NOT NULL,
    expires_at   INTEGER NOT NULL,
    time_created INTEGER NOT NULL,
    time_updated INTEGER NOT NULL
) STRICT;

CREATE TABLE session_skill (
    session_id   TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
    skill_id     TEXT NOT NULL,
    time_created INTEGER NOT NULL,
    PRIMARY KEY (session_id, skill_id)
) STRICT;

-- legacy-delta sync state (dev bridge: legacy -> ocserve additive pulls;
-- dropped relevance once the final migration lands — PLAN §17)
CREATE TABLE import_sync (
    session_id TEXT PRIMARY KEY,
    cursor TEXT,
    last_sync_ms INTEGER NOT NULL DEFAULT 0
) STRICT;

-- content search over part payloads (trigram = substring semantics >=3
-- chars — W1; LIKE fallback for shorter needles at the query layer).
-- text holds the UNCOMPRESSED stored JSON even for blobbed parts, so
-- zstd payloads stay searchable. ad/au triggers keep the FTS shadow in
-- lockstep; FK cascade fires them on session/msg/part deletion (proven:
-- child triggers fire on FK cascade with recursive_triggers=OFF).
-- Rowid contract (PERF-10X S-A, v10): rowid = time_created * 1048576 + slot
-- so ORDER BY rowid == the search contract order (time DESC, insert order
-- within the ms) and the fts walk early-terminates at LIMIT instead of
-- materializing the corpus match set (E1: 5.9s -> 0.2ms warm). Allocated by
-- part_search_upsert_ops (max+1 within the ms range; % 1048576 makes a
-- pathological overflow a loud PK conflict). message_id FK makes a missing
-- msg impossible (rowid expr would otherwise be NULL -> auto-assign).
CREATE TABLE part_search (
    rowid      INTEGER PRIMARY KEY,
    part_id    TEXT NOT NULL UNIQUE REFERENCES msg_part(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL,
    message_id TEXT NOT NULL REFERENCES msg(id) ON DELETE CASCADE,
    text       TEXT NOT NULL
) STRICT;

CREATE INDEX idx_part_search_session ON part_search(session_id);

CREATE VIRTUAL TABLE part_search_fts USING fts5(
    text, content='part_search', content_rowid='rowid', tokenize='trigram'
);

CREATE TRIGGER part_search_ai AFTER INSERT ON part_search BEGIN
    INSERT INTO part_search_fts(rowid, text) VALUES (new.rowid, new.text);
END;
CREATE TRIGGER part_search_rt AFTER INSERT ON part_search
WHEN (NEW.rowid / 1048576) <> (SELECT time_created FROM msg WHERE id = NEW.message_id)
BEGIN
    SELECT RAISE(ABORT, 'part_search rowid/time mismatch (encoding overflow or direct rowid write)');
END;
CREATE TRIGGER part_search_ad AFTER DELETE ON part_search BEGIN
    INSERT INTO part_search_fts(part_search_fts, rowid, text)
    VALUES ('delete', old.rowid, old.text);
END;
CREATE TRIGGER part_search_au AFTER UPDATE ON part_search BEGIN
    INSERT INTO part_search_fts(part_search_fts, rowid, text)
    VALUES ('delete', old.rowid, old.text);
    INSERT INTO part_search_fts(rowid, text) VALUES (new.rowid, new.text);
END;

-- blob chunk index: content-addressed, fixed-size rows (STORAGE.md §4)
CREATE TABLE blob_chunk (
    sha       TEXT NOT NULL,
    ord       INTEGER NOT NULL,
    byte_len  INTEGER NOT NULL,
    PRIMARY KEY (sha, ord)
) STRICT, WITHOUT ROWID;

-- blob objects: total length + codec, GC bookkeeping
CREATE TABLE blob_object (
    sha        TEXT PRIMARY KEY,
    byte_len   INTEGER NOT NULL,
    chunk_cnt  INTEGER NOT NULL,
    codec      TEXT NOT NULL DEFAULT 'zstd',
    created_at INTEGER NOT NULL,
    deleted_at INTEGER
) STRICT;

CREATE TABLE import_manifest (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

-- compaction projection (M6): one row per compaction anchor part — assembly
-- needs the LAST anchor + tail BEFORE a forward streaming pass (COMPACTION
-- §5 P1); maintained by the part helpers exactly like part_search.
CREATE TABLE compaction (
    session_id     TEXT NOT NULL,
    part_id        TEXT NOT NULL UNIQUE REFERENCES msg_part(id) ON DELETE CASCADE,
    user_msg_id    TEXT NOT NULL REFERENCES msg(id) ON DELETE CASCADE,
    auto           INTEGER NOT NULL DEFAULT 0,
    overflow       INTEGER NOT NULL DEFAULT 0,
    tail_start_id  TEXT,
    summary_msg_id TEXT REFERENCES msg(id) ON DELETE SET NULL,
    time_ms        INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX idx_compaction_session ON compaction(session_id, time_ms);
";

/// Apply schema to a fresh DB and stamp user_version. Handles 0→current,
/// 1→current (session columns + message tables), 2→3 (message tables);
/// refuses anything else.
pub fn migrate(conn: &Connection) -> Result<()> {
    let t0 = std::time::Instant::now();
    // Pre-migration snapshot, taken HERE rather than in the writer.
    //
    // The backup used to live in `Writer::spawn`, which is too late on the
    // `serve` path: `boot_checks` migrates the database before the writer is
    // constructed (`ocserve-cli/src/lib.rs`), so the writer then saw
    // `user_version == SCHEMA_VERSION` and skipped the backup — the safety net
    // never fired for exactly the migration it exists for (found by the
    // 2026-11-12 SRE review). Doing it inside `migrate` covers every caller:
    // boot checks, the writer, the importer, and tests.
    crate::writer::backup_before_migration(conn)?;
    apply_migrations(conn)?;
    let t1 = std::time::Instant::now();
    post_maintenance(conn)?;
    let t2 = std::time::Instant::now();
    // Boot-cost visibility: the 2026-10-07 deploy spent 5m40s silent between
    // process start and boot checks, with no log line to attribute it to.
    tracing::info!(
        "migrate: schema {:.0}ms, maintenance {:.0}ms (total {:.0}ms)",
        t1.duration_since(t0).as_millis(),
        t2.duration_since(t1).as_millis(),
        t2.duration_since(t0).as_millis()
    );
    Ok(())
}

/// Boot maintenance (PERF-10X stmt/pragma audit, 2026-10-07) — runs on
/// EVERY writer spawn, including steady-state (no-migration) boots:
/// 1. `PRAGMA optimize=0x10002` is the docs' verbatim recommendation for
///    long-lived connections ("when first opened, then hourly") — we were
///    violating it: the old call lived only in `create_new` (which runs
///    BEFORE tables exist = perpetual no-op) and the hourly tick needs 240
///    WRITE batches (GET-load benchmark runs made zero => fixture dbs had
///    stat1=0 forever, planner ran blind; measured on the fixture:
///    optimize(-1) listed 7 pending ANALYZEs). optimize self-limits its
///    ANALYZE (3.46+; 0x00010 bit) so the boot cost is ~0.09 s worst case
///    — no analysis_limit needed (docs: "applications that use optimize
///    ... do not need to set an analysis limit").
/// 2. FTS segment merge — **REMOVED from this path (2026-10-08)**. The
///    fixture had measured it at -32% search / -15% LIKE-shaped walk, but the
///    LIVE 1.6 GB db measured the same statement at **175,796 ms (2m56s)**
///    with serve blocked the whole time (boot went from seconds to ~3 minutes;
///    an earlier deploy without timing showed 5m40s of unattributable silence).
///    A second writer spawn 3 s later measured 0 ms, proving the cost is the
///    merge itself, not the call. FTS5's default automerge already maintains
///    segments during normal inserts, and S-A's early-termination walk keeps
///    search in the millisecond class, so the -32% fixture win does not pay
///    for a 3-minute boot. Re-add only as offline maintenance if a real search
///    regression is observed: `sqlite3 ocserve.db
///    "INSERT INTO part_search_fts(part_search_fts) VALUES('optimize');"`.
fn post_maintenance(conn: &Connection) -> Result<()> {
    // STATISTICS work, not schema: losing it only means the planner runs
    // without fresh stats until the next hourly tick, which is strictly
    // better than refusing to boot. A boot that dies here takes the server
    // with it — hit in the load harness (2026-10-07), where a stale fixture
    // wipe left a second connection holding the write lock and
    // `PRAGMA optimize` failed with SQLITE_BUSY, so `ocserve serve` exited 1
    // and the harness reported "never healthy". Fail-fast is right for
    // migration DDL (STORAGE §1) and wrong for this.
    //
    // `busy_timeout` does not cover this: it applies to lock acquisition, and
    // a *statement-level* BUSY on a pragma can still surface immediately —
    // hence `retry_busy` (bounded retry with backoff, then warn and
    // continue), which is unit-tested with synthetic errors so the loudness
    // rule does not depend on being able to provoke SQLite.
    let t_opt = std::time::Instant::now();
    retry_busy("post_maintenance: optimize", || {
        conn.pragma_update(None, "optimize", "0x10002")
            .context("optimize")
    })?;
    tracing::info!(
        "post_maintenance: optimize {:.0}ms",
        t_opt.elapsed().as_millis()
    );
    Ok(())
}

/// Run a maintenance statement with bounded retry on write-lock contention
/// ONLY. `database is locked` → up to `ATTEMPTS` (100/200/300/400 ms
/// backoff), then WARN and return Ok (the caller's work is deferred to the
/// next tick). Any other error → propagated immediately: non-contention
/// failures stay loud.
fn retry_busy(label: &str, mut f: impl FnMut() -> anyhow::Result<()>) -> anyhow::Result<()> {
    const ATTEMPTS: u32 = 5;
    let mut last: Option<anyhow::Error> = None;
    for n in 1..=ATTEMPTS {
        match f() {
            Ok(()) => {
                last = None;
                break;
            }
            Err(e) => {
                let busy = e.root_cause().to_string().contains("database is locked");
                if !busy {
                    return Err(e);
                }
                last = Some(e);
                if n < ATTEMPTS {
                    std::thread::sleep(std::time::Duration::from_millis(100 * u64::from(n)));
                }
            }
        }
    }
    if let Some(e) = last {
        tracing::warn!(
            "{label} skipped after {ATTEMPTS} attempts (deferred to the next tick): {e:#}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod retry_policy_tests {
    use super::retry_busy;

    fn busy() -> anyhow::Error {
        anyhow::anyhow!("SQLITE_BUSY: database is locked")
    }

    #[test]
    fn contention_is_retried_bounded_then_deferred() {
        let mut calls = 0u32;
        let res = retry_busy("t", || {
            calls += 1;
            Err(busy())
        });
        assert!(res.is_ok(), "contention must end in a defer, not an error");
        assert_eq!(calls, 5, "exactly ATTEMPTS tries, never unbounded");
    }

    #[test]
    fn non_contention_errors_propagate_on_the_first_try() {
        let mut calls = 0u32;
        let res = retry_busy("t", || {
            calls += 1;
            Err(anyhow::anyhow!("disk I/O error"))
        });
        let err = res.expect_err("a real failure must not be swallowed");
        assert_eq!(calls, 1, "no retry burn for non-contention errors");
        let msg = format!("{err:#}");
        assert!(
            !msg.contains("database is locked"),
            "must be the real error"
        );
        assert!(msg.contains("disk I/O error"), "got: {msg}");
    }

    #[test]
    fn success_after_transient_contention_clears_the_defer() {
        let mut calls = 0u32;
        let res = retry_busy("t", || {
            calls += 1;
            if calls < 3 { Err(busy()) } else { Ok(()) }
        });
        assert!(res.is_ok());
        assert_eq!(calls, 3, "recovered on the 3rd attempt");
    }

    #[test]
    fn busy_marker_must_match_the_sqlite_wording() {
        // the swallow is scoped to this exact substring: a mis-scoped check
        // would either hide real failures or burn the whole budget on them
        let other =
            anyhow::anyhow!("database is locked by another process with a different reason");
        let msg = format!("{}", other.root_cause());
        assert!(msg.contains("database is locked"), "marker check wording");
    }
}

fn apply_migrations(conn: &Connection) -> Result<()> {
    let ver: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("user_version readable");
    if ver == SCHEMA_VERSION {
        return Ok(());
    }
    // Step loop (fixes a latent flaw: the old one-shot match stamped
    // user_version = SCHEMA even when intermediate arms were skipped, so a
    // v1/v2 database would silently miss later steps' DDL). Fresh DBs (0)
    // get the current DDL and jump straight to SCHEMA_VERSION; every other
    // version advances exactly one step per pass.
    //
    // ATOMICITY (2026-10-28): each step's DDL and its `user_version` stamp are
    // ONE transaction. They used to be two independent writes, so a crash in
    // between left a database whose tables existed but whose version still
    // said the old number — and every subsequent boot then re-ran the DDL and
    // failed with "table session already exists", permanently. Found by a
    // mutation run whose mutant made `crash_fuzz` fail with exactly that
    // message at iter 22; reproduced deterministically by rewinding
    // `user_version` after a successful migrate. SQLite DDL is transactional,
    // so the fix is the standard one: BEGIN, do the step, stamp, COMMIT.
    loop {
        let ver: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if ver == SCHEMA_VERSION {
            break;
        }
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let step: Result<()> = (|| {
            match ver {
                0 => {
                    // Fresh database: the current DDL IS the migration, so stamp
                    // the final version directly (one step, no loop pass). The
                    // trailing bump below would otherwise re-stamp it.
                    //
                    // SELF-HEAL (2026-10-28): `user_version = 0` with the schema
                    // already present is the exact crash window the old code left
                    // open — DDL committed, version stamp not. Re-running the DDL
                    // then failed with "table session already exists" on EVERY
                    // boot, permanently. Version 0 can only mean "nothing applied
                    // yet", so if the tables are there the DDL was applied and only
                    // the stamp is missing: stamp it. New steps are atomic now, so
                    // this is the last window of its kind.
                    let has_schema: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='session'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                    if has_schema > 0 {
                        tracing::warn!(
                            "schema: user_version=0 but the schema exists (interrupted \
                             first migrate before 2026-10-28) — stamping version \
                             {SCHEMA_VERSION} instead of re-running DDL"
                        );
                        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                        return Ok(());
                    }
                    conn.execute_batch(DDL)?;
                    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                    return Ok(());
                }
                1 => {
                    // v1→v2: session list fields (PLAN F1 — TUI/oc-remote list shape).
                    conn.execute_batch(
                        "ALTER TABLE session ADD COLUMN path TEXT NOT NULL DEFAULT '';
                 ALTER TABLE session ADD COLUMN agent TEXT;
                 ALTER TABLE session ADD COLUMN model TEXT;
                 ALTER TABLE session ADD COLUMN cost REAL NOT NULL DEFAULT 0;
                 ALTER TABLE session ADD COLUMN summary_additions INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE session ADD COLUMN summary_deletions INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE session ADD COLUMN summary_files INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE session ADD COLUMN tokens_input INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE session ADD COLUMN tokens_output INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE session ADD COLUMN tokens_reasoning INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE session ADD COLUMN tokens_cache_read INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE session ADD COLUMN tokens_cache_write INTEGER NOT NULL DEFAULT 0;",
                    )?;
                    migrate_message_tables(conn)?;
                }
                2 => {
                    migrate_message_tables(conn)?;
                }
                3 => {
                    // v3→v4: session-scoped part index (M3 latency gate: count(*) on
                    // the 16k-msg session was an 86ms table scan without it).
                    conn.execute_batch(
                        "CREATE INDEX IF NOT EXISTS idx_part_session ON msg_part(session_id, seq);",
                    )?;
                }
                4 => {
                    // v4→v5: cursor-paging window index (session_id, time_created, id)
                    // — tuple-ordered before/limit pages without scanning the session.
                    conn.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_msg_page ON msg(session_id, time_created, id);",
                )?;
                }
                5 => {
                    // v5→v6: legacy-delta sync state (additive bridge; see sync.rs)
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS import_sync (
                    session_id TEXT PRIMARY KEY,
                    cursor TEXT,
                    last_sync_ms INTEGER NOT NULL DEFAULT 0
                ) STRICT;",
                    )?;
                }
                6 => {
                    // v6→v7: part content search (W1). Trigram stack + drop the
                    // dead title tables (search_doc/search_fts never populated —
                    // count=0 live; title search runs in-memory contains).
                    // Backfill runs at boot (store::backfill_part_search).
                    conn.execute_batch(
                        "CREATE TABLE part_search (
                        rowid      INTEGER PRIMARY KEY,
                        part_id    TEXT NOT NULL UNIQUE REFERENCES msg_part(id) ON DELETE CASCADE,
                        session_id TEXT NOT NULL,
                        message_id TEXT NOT NULL,
                        text       TEXT NOT NULL
                    ) STRICT;
                    CREATE VIRTUAL TABLE part_search_fts USING fts5(
                        text, content='part_search', content_rowid='rowid', tokenize='trigram'
                    );
                    CREATE TRIGGER part_search_ai AFTER INSERT ON part_search BEGIN
                        INSERT INTO part_search_fts(rowid, text) VALUES (new.rowid, new.text);
                    END;
                    CREATE TRIGGER part_search_ad AFTER DELETE ON part_search BEGIN
                        INSERT INTO part_search_fts(part_search_fts, rowid, text)
                        VALUES ('delete', old.rowid, old.text);
                    END;
                    CREATE TRIGGER part_search_au AFTER UPDATE ON part_search BEGIN
                        INSERT INTO part_search_fts(part_search_fts, rowid, text)
                        VALUES ('delete', old.rowid, old.text);
                        INSERT INTO part_search_fts(rowid, text) VALUES (new.rowid, new.text);
                    END;
                    DROP TABLE IF EXISTS search_fts;
                    DROP TABLE IF EXISTS search_doc;",
                    )?;
                }
                7 => {
                    // v7→v8: compaction projection (M6, COMPACTION.md §4).
                    // Backfill of pre-existing anchors runs at boot
                    // (store::backfill_compaction).
                    conn.execute_batch(
                    "CREATE TABLE compaction (
                        session_id     TEXT NOT NULL,
                        part_id        TEXT NOT NULL UNIQUE REFERENCES msg_part(id) ON DELETE CASCADE,
                        user_msg_id    TEXT NOT NULL REFERENCES msg(id) ON DELETE CASCADE,
                        auto           INTEGER NOT NULL DEFAULT 0,
                        overflow       INTEGER NOT NULL DEFAULT 0,
                        tail_start_id  TEXT,
                        summary_msg_id TEXT REFERENCES msg(id) ON DELETE SET NULL,
                        time_ms        INTEGER NOT NULL DEFAULT 0
                    ) STRICT;
                    CREATE INDEX idx_compaction_session ON compaction(session_id, time_ms);",
                )?;
                }
                8 => {
                    // v8→v9: persisted per-session "always" permission keys
                    // (K-ALWAYS — was in-memory only; lost on restart).
                    conn.execute_batch("ALTER TABLE session ADD COLUMN permission TEXT;")?;
                }
                9 => {
                    // v9->v10: time-encoded part_search rowids (PERF-10X S-A).
                    // Rowid reorder cannot happen in place (PK collisions mid-
                    // shuffle) — full rebuild in one transaction: copy with dense
                    // per-ms ranks, swap, rebuild the fts shadow, recreate the
                    // triggers (dropping the table kills them), add the session
                    // index and the rowid/time invariant trigger.
                    let step = |label: &str, sql: &str| -> Result<()> {
                        let t = std::time::Instant::now();
                        conn.execute_batch(sql)?;
                        tracing::info!(
                            "migrate v9->v10: {label} took {:.1}s",
                            t.elapsed().as_secs_f32()
                        );
                        Ok(())
                    };
                    let (rows, bytes): (i64, i64) = conn.query_row(
                        "SELECT count(*), coalesce(sum(length(text)), 0) FROM part_search",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    tracing::info!(
                        "migrate v9->v10: time-encoded part_search rowids — {rows} rows, {bytes} bytes text; the trigram fts rebuild is the long step (measured ~5-9 min on a 1.5GB db, one-time; fresh imports skip this path)"
                    );
                    step(
                        "create+copy",
                        "CREATE TABLE part_search_v10 (
                        rowid      INTEGER PRIMARY KEY,
                        part_id    TEXT NOT NULL UNIQUE REFERENCES msg_part(id) ON DELETE CASCADE,
                        session_id TEXT NOT NULL,
                        message_id TEXT NOT NULL REFERENCES msg(id) ON DELETE CASCADE,
                        text       TEXT NOT NULL
                    ) STRICT;
                    INSERT INTO part_search_v10 (rowid, part_id, session_id, message_id, text)
                    SELECT m.time_created * 1048576
                         + (ROW_NUMBER() OVER (PARTITION BY m.time_created ORDER BY ps.rowid) - 1),
                           ps.part_id, ps.session_id, ps.message_id, ps.text
                    FROM part_search ps JOIN msg m ON m.id = ps.message_id;",
                    )?;
                    step(
                        "drop old+swap",
                        "DROP TABLE part_search_fts;
                    DROP TABLE part_search;
                    ALTER TABLE part_search_v10 RENAME TO part_search;
                    CREATE INDEX idx_part_search_session ON part_search(session_id);",
                    )?;
                    step(
                        "create fts + rebuild (long)",
                        "CREATE VIRTUAL TABLE part_search_fts USING fts5(
                        text, content='part_search', content_rowid='rowid', tokenize='trigram'
                    );
                    INSERT INTO part_search_fts(part_search_fts) VALUES('rebuild');",
                    )?;
                    step(
                    "triggers",
                    "CREATE TRIGGER part_search_ai AFTER INSERT ON part_search BEGIN
                        INSERT INTO part_search_fts(rowid, text) VALUES (new.rowid, new.text);
                    END;
                    CREATE TRIGGER part_search_ad AFTER DELETE ON part_search BEGIN
                        INSERT INTO part_search_fts(part_search_fts, rowid, text)
                        VALUES ('delete', old.rowid, old.text);
                    END;
                    CREATE TRIGGER part_search_au AFTER UPDATE ON part_search BEGIN
                        INSERT INTO part_search_fts(part_search_fts, rowid, text)
                        VALUES ('delete', old.rowid, old.text);
                        INSERT INTO part_search_fts(rowid, text) VALUES (new.rowid, new.text);
                    END;
                    CREATE TRIGGER part_search_rt AFTER INSERT ON part_search
                    WHEN (NEW.rowid / 1048576) <> (SELECT time_created FROM msg WHERE id = NEW.message_id)
                    BEGIN
                        SELECT RAISE(ABORT, 'part_search rowid/time mismatch (encoding overflow or direct rowid write)');
                    END;",
                )?;
                    tracing::info!("migrate v9->v10: step complete");
                }
                10 => {
                    // v10->v11: session revert marker (K-REVERT). The v1 revert
                    // route sets {messageID, partID?, snapshot?, diff?} on the
                    // session info and unrevert clears it; file-level snapshot
                    // restore is the snapshot engine (SNAPSHOT.md). JSON text.
                    // Guard: idempotent when a test rewinds user_version without
                    // dropping the column (the version gate normally prevents
                    // re-runs; the guard keeps rewind-based arms composable).
                    let has: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM pragma_table_info('session') WHERE name = 'revert'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                    if has == 0 {
                        conn.execute_batch("ALTER TABLE session ADD COLUMN revert TEXT;")?;
                    }
                }
                11 => {
                    // v11->v12: event retention prune index (perf dive 2026-10-11).
                    // The age DELETE ran as an unindexed full scan of `event`
                    // (EQP: SCAN event) INSIDE the writer transaction every 1024th
                    // durable append; the cap-window DELETE additionally built a
                    // temp b-tree over all rows (ROW_NUMBER window). Measured on
                    // the live DB: event = 166k rows / 317 MB. The (time_created)
                    // index makes the age delete a seek; `idx_event_session`
                    // already exists for the cap window. The migration itself is
                    // a one-time index build (fast on any realistic event table —
                    // it is a narrow integer key).
                    // Guard: synthetic/replayed v1 fixtures may not carry the
                    // event table yet (same composability rule as v10->v11) —
                    // index only when the table exists.
                    let has: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='event'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                    if has > 0 {
                        conn.execute_batch(
                            "CREATE INDEX IF NOT EXISTS idx_event_time ON event(time_created);",
                        )?;
                    }
                }
                12 => {
                    // v12->v13: v2 inbox + instruction state (V2-PLAN.md P2).
                    // Additive tables only (see DDL above); the migration is a
                    // pure CREATE — no data movement, no index rebuild, fast on
                    // any DB size. Guard: rewind-based test arms may re-run this
                    // step without dropping the tables (same composability rule
                    // as v10->v11 / v11->v12).
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS session_inbox (
                        id           TEXT PRIMARY KEY,
                        session_id   TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
                        type         TEXT NOT NULL,
                        payload      TEXT NOT NULL,
                        delivery     TEXT NOT NULL DEFAULT 'steer',
                        enqueued_seq INTEGER NOT NULL,
                        time_created INTEGER NOT NULL
                    ) STRICT;
                    CREATE INDEX IF NOT EXISTS idx_inbox_session
                        ON session_inbox(session_id, delivery, enqueued_seq);
                    CREATE UNIQUE INDEX IF NOT EXISTS idx_inbox_seq
                        ON session_inbox(session_id, enqueued_seq);
                    CREATE TABLE IF NOT EXISTS instruction_blob (
                        hash  TEXT PRIMARY KEY,
                        value TEXT NOT NULL
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS instruction_state (
                        session_id     TEXT PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
                        epoch_start    INTEGER NOT NULL DEFAULT 0,
                        through_seq    INTEGER NOT NULL DEFAULT 0,
                        initial_values TEXT NOT NULL DEFAULT '{}',
                        current_values TEXT NOT NULL DEFAULT '{}'
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS instruction_entry (
                        session_id   TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
                        key          TEXT NOT NULL,
                        value        TEXT NOT NULL,
                        removed      INTEGER NOT NULL DEFAULT 0,
                        time_created INTEGER NOT NULL,
                        time_updated INTEGER NOT NULL,
                        PRIMARY KEY (session_id, key)
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS execution_claim (
                        session_id      TEXT PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
                        claimed_ms      INTEGER NOT NULL,
                        resume_attempts INTEGER NOT NULL DEFAULT 0
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS form (
                        id           TEXT PRIMARY KEY,
                        session_id   TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
                        title        TEXT NOT NULL DEFAULT '',
                        metadata     TEXT NOT NULL DEFAULT '{}',
                        fields       TEXT NOT NULL DEFAULT '[]',
                        state        TEXT NOT NULL DEFAULT 'pending',
                        answer       TEXT,
                        time_created INTEGER NOT NULL,
                        time_updated INTEGER NOT NULL
                    ) STRICT;
                    CREATE INDEX IF NOT EXISTS idx_form_session
                        ON form(session_id, time_created);",
                    )?;
                }
                13 => {
                    // v13->v14: credentials + session environment (gap closure).
                    // Pure CREATE, no data movement (same fast-path rule as v12).
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS credential (
                        id             TEXT PRIMARY KEY,
                        integration_id TEXT,
                        label          TEXT NOT NULL,
                        value          TEXT NOT NULL,
                        connector_id   TEXT,
                        method_id      TEXT,
                        active         INTEGER,
                        time_created   INTEGER NOT NULL,
                        time_updated   INTEGER NOT NULL
                    ) STRICT;
CREATE TABLE IF NOT EXISTS session_environment (
                        session_id   TEXT PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
                        variables    TEXT NOT NULL DEFAULT '{}',
                        time_updated INTEGER NOT NULL
                    ) STRICT;",
                    )?;
                }
                14 => {
                    // v14→v15 (security review F3): the `permission` column was
                    // OVERLOADED — `session_grant_always` stores its always-keys
                    // there as a `["perm\tpat"]` string array, while the `task`
                    // tool stored a derived ruleset there as `[{permission,...}]`
                    // objects. Each writer read the other's shape as "empty" and
                    // OVERWROTE it, so a subagent's "always" reply wiped its
                    // derived deny rules (privilege regression). Split: the
                    // `permission` column stays the always-grants; a new
                    // `subagent_rules` column holds the derived child ruleset.
                    // SQLite has no `ADD COLUMN IF NOT EXISTS`, and a fresh v15 DB
                    // already carries the column — guard on the column set so the
                    // arm is idempotent (migration-order tests rewind user_version).
                    let has_col: bool = conn
                        .prepare("PRAGMA table_info(session)")?
                        .query_map([], |r| r.get::<_, String>(1))?
                        .filter_map(|r| r.ok())
                        .any(|name| name == "subagent_rules");
                    if !has_col {
                        conn.execute_batch("ALTER TABLE session ADD COLUMN subagent_rules TEXT;")?;
                    }
                }
                15 => {
                    // v15->v16 (v2 2.2.5 tier): scheduled session wake-ups.
                    // Pure CREATE, no data movement. A schedule names a session,
                    // a prompt, a `when` spec and a status; the runner reads
                    // `next_due_ms` to decide when to dispatch.
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS schedule (
                        id           TEXT PRIMARY KEY,
                        session_id   TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
                        name         TEXT NOT NULL DEFAULT '',
                        prompt       TEXT NOT NULL,
                        when_json    TEXT NOT NULL,
                        tz           TEXT NOT NULL DEFAULT '',
                        condition_json TEXT,
                        ends_json    TEXT,
                        status       TEXT NOT NULL DEFAULT 'active',
                        next_due_ms  INTEGER,
                        ends_at_ms   INTEGER,
                        remaining_runs INTEGER,
                        run_count    INTEGER NOT NULL DEFAULT 0,
                        time_created INTEGER NOT NULL,
                        time_updated INTEGER NOT NULL
                    ) STRICT;
                    CREATE INDEX IF NOT EXISTS idx_schedule_due
                        ON schedule(status, next_due_ms);
                    CREATE INDEX IF NOT EXISTS idx_schedule_session
                        ON schedule(session_id, time_created);",
                    )?;
                }
                16 => {
                    // v16->v17: the `/goal` loop's per-session state (a port of
                    // upstream's v2 built-in `opencode.goal` plugin, which keeps
                    // it in plugin storage). One row per session: children and
                    // forks start without a goal, exactly as upstream's
                    // per-session storage key does. Pure CREATE, no data move.
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS session_goal (
                        session_id  TEXT PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
                        id          TEXT NOT NULL,
                        objective   TEXT NOT NULL,
                        status      TEXT NOT NULL,
                        reason      TEXT,
                        rounds      INTEGER NOT NULL DEFAULT 0,
                        max_rounds  INTEGER NOT NULL DEFAULT 50,
                        stalls      INTEGER,
                        boot        TEXT NOT NULL,
                        updated_at  INTEGER NOT NULL
                    ) STRICT;
                    CREATE INDEX IF NOT EXISTS idx_goal_status
                        ON session_goal(status);",
                    )?;
                }
                17 => {
                    // v17->v18: schedule FIRING bookkeeping. v16 stored a
                    // schedule and never ran it (shape without mutation), so a
                    // user-created wake-up silently never happened. The runner
                    // needs the reference's own state: when it last fired and
                    // with what outcome, how many checks, consecutive failures,
                    // a back-off instant, and the admitted message id (used to
                    // reconcile a crash between admission and delivery).
                    // Idempotent: migration-order tests rewind user_version.
                    let cols: Vec<String> = conn
                        .prepare("PRAGMA table_info(schedule)")?
                        .query_map([], |r| r.get::<_, String>(1))?
                        .filter_map(|r| r.ok())
                        .collect();
                    for (name, ddl) in [
                        (
                            "last_fired_at",
                            "ALTER TABLE schedule ADD COLUMN last_fired_at INTEGER;",
                        ),
                        (
                            "last_outcome",
                            "ALTER TABLE schedule ADD COLUMN last_outcome TEXT;",
                        ),
                        (
                            "checks",
                            "ALTER TABLE schedule ADD COLUMN checks INTEGER NOT NULL DEFAULT 0;",
                        ),
                        (
                            "failures",
                            "ALTER TABLE schedule ADD COLUMN failures INTEGER NOT NULL DEFAULT 0;",
                        ),
                        (
                            "retry_at",
                            "ALTER TABLE schedule ADD COLUMN retry_at INTEGER;",
                        ),
                        (
                            "last_message_id",
                            "ALTER TABLE schedule ADD COLUMN last_message_id TEXT;",
                        ),
                    ] {
                        if !cols.iter().any(|c| c == name) {
                            conn.execute_batch(ddl)?;
                        }
                    }
                }
                18 => {
                    // v18->v19: project-level saved permissions. `GET
                    // /api/permission/saved` answered `[]` and the PATCH/DELETE
                    // routes were 204 no-ops, yet the shipped web UI lists,
                    // edits and removes saved permissions — so a user's "always
                    // (this project)" vanished on the next screen. Upstream
                    // keeps these in `PermissionTable`, keyed by project, with a
                    // unique (project, action, resource) that makes a duplicate
                    // edit a ConflictError. Pure CREATE.
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS permission_saved (
                        id             TEXT PRIMARY KEY,
                        project_id     TEXT NOT NULL,
                        action         TEXT NOT NULL,
                        resource       TEXT NOT NULL,
                        time_created   INTEGER NOT NULL,
                        time_updated   INTEGER NOT NULL
                    ) STRICT;
                    CREATE UNIQUE INDEX IF NOT EXISTS idx_permission_saved_unique
                        ON permission_saved(project_id, action, resource);
                    CREATE INDEX IF NOT EXISTS idx_permission_saved_project
                        ON permission_saved(project_id);",
                    )?;
                }
                19 => {
                    // v19->v20: the v2 message list declared `type=` and
                    // `order=` on `GET /api/session/{id}/message` while the
                    // handler read neither, so a filtered request silently got
                    // every type. Filtering has to happen in SQL *before* the
                    // limit or a page comes back short. The type is derived
                    // (role + the `synthetic` marker), never bound by callers,
                    // so no writer can forget it.
                    //
                    // Idempotent: a rewound version stamp (or a partially
                    // applied step) must not re-ADD an existing column.
                    //
                    // `table_xinfo`, NOT `table_info`: the latter omits
                    // generated columns entirely, so this check would never see
                    // v2_type and the re-ADD would fail with "duplicate column
                    // name" (found by the v9 rewind test).
                    let cols: Vec<String> = conn
                        .prepare("SELECT name FROM pragma_table_xinfo('msg')")?
                        .query_map([], |r| r.get::<_, String>(0))?
                        .filter_map(|r| r.ok())
                        .collect();
                    if !cols.iter().any(|c| c == "v2_type") {
                        conn.execute_batch(
                            "ALTER TABLE msg ADD COLUMN v2_type TEXT
                                GENERATED ALWAYS AS (
                                    CASE
                                        WHEN role = 'user' THEN
                                            CASE
                                                WHEN json_valid(info) AND json_extract(info, '$.synthetic') = 1
                                                    THEN 'synthetic'
                                                ELSE 'user'
                                            END
                                        ELSE role
                                    END
                                ) VIRTUAL;",
                        )?;
                    }
                    conn.execute_batch(
                        "CREATE INDEX IF NOT EXISTS idx_msg_v2_type ON msg(session_id, v2_type, seq);",
                    )?;
                }
                20 => {
                    // v20->v21: the v2 session list declares `archived=` and the
                    // handler ignored it, so archived sessions could not be
                    // filtered out. Upstream stores a nullable `time_archived`
                    // (NULL = live), which keeps "omit this filter" (include
                    // both) distinguishable from `archived=false`.
                    let cols: Vec<String> = conn
                        .prepare("SELECT name FROM pragma_table_xinfo('session')")?
                        .query_map([], |r| r.get::<_, String>(0))?
                        .filter_map(|r| r.ok())
                        .collect();
                    if !cols.iter().any(|c| c == "time_archived") {
                        conn.execute_batch(
                            "ALTER TABLE session ADD COLUMN time_archived INTEGER;",
                        )?;
                    }
                }
                21 => {
                    // v21->v22 (v2 2.6.3): schedule -> automation plus the new
                    // experimental families (blob meta, env secrets, spaces,
                    // push, machines, session skills). Existing schedule rows
                    // are CONVERTED (not dropped): prompt actions become
                    // automation rows with their trigger/tz kept, status mapped
                    // from active/paused/done. A schedule with a `when` that
                    // has no automation equivalent (condition) still keeps its
                    // trigger; conditions are not evaluated (D-AUTOMATION-COND).
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS automation (
                        id             TEXT PRIMARY KEY,
                        name           TEXT NOT NULL,
                        project_id     TEXT NOT NULL DEFAULT 'global',
                        session_id     TEXT REFERENCES session(id) ON DELETE CASCADE,
                        directory      TEXT NOT NULL DEFAULT '',
                        trigger_json   TEXT NOT NULL,
                        tz             TEXT NOT NULL DEFAULT '',
                        action_json    TEXT NOT NULL,
                        expires_at     INTEGER,
                        timeout        TEXT,
                        state_json     TEXT,
                        status         TEXT NOT NULL DEFAULT 'active',
                        next_due_ms    INTEGER,
                        run_count      INTEGER NOT NULL DEFAULT 0,
                        remaining_runs INTEGER,
                        last_run_at    INTEGER,
                        last_outcome   TEXT,
                        last_output    TEXT,
                        running        INTEGER NOT NULL DEFAULT 0,
                        time_created   INTEGER NOT NULL,
                        time_updated   INTEGER NOT NULL
                    ) STRICT;
                    CREATE INDEX IF NOT EXISTS idx_automation_due
                        ON automation(status, next_due_ms);
                    CREATE INDEX IF NOT EXISTS idx_automation_session
                        ON automation(session_id, time_created);
                    CREATE TABLE IF NOT EXISTS blob_meta (
                        id          TEXT PRIMARY KEY,
                        sha         TEXT NOT NULL,
                        session_id  TEXT,
                        mime        TEXT NOT NULL,
                        bytes       INTEGER NOT NULL,
                        name        TEXT,
                        metadata    TEXT,
                        time_created INTEGER NOT NULL,
                        time_updated INTEGER NOT NULL,
                        deleted_at  INTEGER
                    ) STRICT;
                    CREATE INDEX IF NOT EXISTS idx_blob_meta_session
                        ON blob_meta(session_id, time_created);
                    CREATE INDEX IF NOT EXISTS idx_blob_meta_time
                        ON blob_meta(time_created, id);
                    CREATE TABLE IF NOT EXISTS env_secret (
                        id           TEXT PRIMARY KEY,
                        name         TEXT NOT NULL,
                        value        TEXT NOT NULL,
                        scope        TEXT NOT NULL,
                        project_id   TEXT,
                        time_created INTEGER NOT NULL,
                        time_updated INTEGER NOT NULL
                    ) STRICT;
                    CREATE UNIQUE INDEX IF NOT EXISTS idx_env_secret_key
                        ON env_secret(name, scope, COALESCE(project_id, ''));
                    CREATE TABLE IF NOT EXISTS space (
                        name         TEXT PRIMARY KEY,
                        epoch        TEXT NOT NULL,
                        revision     INTEGER NOT NULL DEFAULT 0,
                        time_updated INTEGER NOT NULL
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS space_entry (
                        space    TEXT NOT NULL REFERENCES space(name) ON DELETE CASCADE,
                        key      TEXT NOT NULL,
                        value    TEXT NOT NULL,
                        revision INTEGER NOT NULL,
                        PRIMARY KEY (space, key)
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS space_change (
                        space    TEXT NOT NULL REFERENCES space(name) ON DELETE CASCADE,
                        revision INTEGER NOT NULL,
                        key      TEXT NOT NULL,
                        value    TEXT,
                        PRIMARY KEY (space, revision, key)
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS push_settings (
                        id           INTEGER PRIMARY KEY CHECK (id = 1),
                        paused       INTEGER NOT NULL DEFAULT 0,
                        until        INTEGER,
                        time_updated INTEGER NOT NULL
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS push_device (
                        id           TEXT PRIMARY KEY,
                        name         TEXT NOT NULL,
                        platform     TEXT NOT NULL,
                        callback_url TEXT NOT NULL,
                        public_key   TEXT NOT NULL,
                        server_public_key TEXT,
                        server_key_pkcs8  TEXT,
                        expires_at   INTEGER NOT NULL,
                        settings_json TEXT NOT NULL DEFAULT '{\"default\":\"all\"}',
                        paused       INTEGER NOT NULL DEFAULT 0,
                        time_created INTEGER NOT NULL,
                        time_updated INTEGER NOT NULL
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS push_session_bell (
                        session_id TEXT PRIMARY KEY,
                        level      TEXT NOT NULL,
                        until      INTEGER,
                        time_updated INTEGER NOT NULL
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS push_device_session_bell (
                        device_id  TEXT NOT NULL REFERENCES push_device(id) ON DELETE CASCADE,
                        session_id TEXT NOT NULL,
                        level      TEXT NOT NULL,
                        until      INTEGER,
                        time_updated INTEGER NOT NULL,
                        PRIMARY KEY (device_id, session_id)
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS machine (
                        name         TEXT PRIMARY KEY,
                        join_token   TEXT NOT NULL,
                        reach_json   TEXT NOT NULL,
                        expires_at   INTEGER NOT NULL,
                        time_created INTEGER NOT NULL,
                        time_updated INTEGER NOT NULL
                    ) STRICT;
                    CREATE TABLE IF NOT EXISTS session_skill (
                        session_id   TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
                        skill_id     TEXT NOT NULL,
                        time_created INTEGER NOT NULL,
                        PRIMARY KEY (session_id, skill_id)
                    ) STRICT;",
                    )?;
                    // Convert legacy schedule rows when the old table is present.
                    let has_sched: bool = conn
                        .query_row(
                            "SELECT count(*) > 0 FROM sqlite_master WHERE type='table' AND name='schedule'",
                            [],
                            |r| r.get(0),
                        )
                        .unwrap_or(false);
                    if has_sched {
                        let now: i64 = crate::now_ms();
                        let mut sel = conn.prepare(
                            "SELECT id, session_id, name, prompt, when_json, tz, status, \
                                    next_due_ms, run_count, last_fired_at, last_outcome, \
                                    time_created, time_updated, condition_json, \
                                    last_message_id, ends_at_ms, remaining_runs \
                               FROM schedule",
                        )?;
                        type LegacyScheduleRow = (
                            String,
                            String,
                            String,
                            String,
                            String,
                            String,
                            String,
                            Option<i64>,
                            i64,
                            Option<i64>,
                            Option<String>,
                            i64,
                            i64,
                            Option<String>,
                            Option<String>,
                            Option<i64>,
                            Option<i64>,
                        );
                        // Propagate row errors: dropping a malformed row would
                        // silently discard a user's scheduled wake-up before
                        // the legacy table is dropped.
                        let rows: Vec<LegacyScheduleRow> = sel
                            .query_map([], |x| {
                                Ok((
                                    x.get(0)?,
                                    x.get(1)?,
                                    x.get(2)?,
                                    x.get(3)?,
                                    x.get(4)?,
                                    x.get(5)?,
                                    x.get(6)?,
                                    x.get(7)?,
                                    x.get(8)?,
                                    x.get(9)?,
                                    x.get(10)?,
                                    x.get(11)?,
                                    x.get(12)?,
                                    x.get(13)?,
                                    x.get(14)?,
                                    x.get(15)?,
                                    x.get(16)?,
                                ))
                            })?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        for r in rows {
                            let (
                                id,
                                sid,
                                name,
                                prompt,
                                when,
                                tz,
                                status,
                                next_due,
                                runs,
                                fired,
                                outcome,
                                created,
                                updated,
                                _cond,
                                _lmid,
                                ends_at,
                                remaining,
                            ) = r;
                            // schedule `when` is already tagged (at/every/cron); an
                            // untagged `in` (legacy client) becomes an `at` instant.
                            let trigger: serde_json::Value =
                                serde_json::from_str(&when).map_err(|e| {
                                    anyhow::anyhow!(
                                        "schedule {id}: invalid when_json ({e}); refusing migration"
                                    )
                                })?;
                            let trigger = if trigger.get("type").is_none() {
                                if let Some(s) = trigger.get("in").and_then(|v| v.as_str()) {
                                    serde_json::json!({"type":"at","at":format!("in {s}")})
                                } else if let Some(s) =
                                    trigger.get("every").and_then(|v| v.as_str())
                                {
                                    serde_json::json!({"type":"every","every":s})
                                } else if let Some(s) = trigger.get("cron").and_then(|v| v.as_str())
                                {
                                    serde_json::json!({"type":"cron","cron":s})
                                } else if let Some(s) = trigger.get("at").and_then(|v| v.as_str()) {
                                    serde_json::json!({"type":"at","at":s})
                                } else {
                                    trigger
                                }
                            } else if trigger.get("type").and_then(|v| v.as_str()) == Some("in") {
                                // The internal legacy trigger tag `in` is not
                                // part of the public Trigger union; migrate to
                                // an `at` instant preserving the delay text.
                                let s = trigger
                                    .get("in")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("1 hour");
                                serde_json::json!({"type":"at","at":format!("in {s}")})
                            } else {
                                trigger
                            };
                            let action = serde_json::json!({
                                "type":"prompt","prompt":prompt,"to":{"session":sid}
                            });
                            let project_id: String = conn
                                .query_row(
                                    "SELECT project_id FROM session WHERE id = ?1",
                                    [&sid],
                                    |x| x.get(0),
                                )
                                .unwrap_or_else(|_| "global".to_string());
                            let directory: String = conn
                                .query_row(
                                    "SELECT directory FROM session WHERE id = ?1",
                                    [&sid],
                                    |x| x.get(0),
                                )
                                .unwrap_or_default();
                            let outcome_v2 = match outcome.as_deref() {
                                Some("fired") => Some("fired"),
                                Some("late") => Some("late"),
                                Some("skipped") => Some("skipped"),
                                Some("failed") => Some("failed"),
                                _ => None,
                            };
                            let _ = (&prompt, &when, &_cond, &_lmid, &now);
                            // A legacy schedule already ended (or had no
                            // remaining runs) must not wake up forever: carry
                            // the run bound and map `ends_at_ms` to `expires_at`.
                            let status = if remaining.is_some_and(|r| r <= 0)
                                || ends_at.is_some_and(|e| now >= e)
                            {
                                "done".to_string()
                            } else {
                                status
                            };
                            conn.execute(
                                "INSERT OR REPLACE INTO automation \
                                 (id, name, project_id, session_id, directory, trigger_json, tz, \
                                  action_json, status, next_due_ms, run_count, remaining_runs, \
                                  last_run_at, last_outcome, running, time_created, time_updated, \
                                  expires_at) \
                                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0,?15,?16,?17)",
                                rusqlite::params![
                                    id,
                                    name,
                                    project_id,
                                    sid,
                                    directory,
                                    trigger.to_string(),
                                    tz,
                                    action.to_string(),
                                    status,
                                    if status == "done" { None } else { next_due },
                                    runs,
                                    remaining,
                                    fired,
                                    outcome_v2,
                                    created,
                                    updated,
                                    ends_at,
                                ],
                            )?;
                        }
                        conn.execute_batch("DROP TABLE schedule;")?;
                    }
                }
                22 => {
                    // v22->v23: add persisted per-device push server key,
                    // legacy schedule remaining-run bound on automation, and
                    // indexes used by blob refcount/delete and space paging.
                    // Column adds are guarded (idempotent after rewinds).
                    for (table, column, ddl) in [
                        (
                            "automation",
                            "remaining_runs",
                            "ALTER TABLE automation ADD COLUMN remaining_runs INTEGER;",
                        ),
                        (
                            "push_device",
                            "server_public_key",
                            "ALTER TABLE push_device ADD COLUMN server_public_key TEXT;",
                        ),
                        (
                            "push_device",
                            "server_key_pkcs8",
                            "ALTER TABLE push_device ADD COLUMN server_key_pkcs8 TEXT;",
                        ),
                    ] {
                        let exists: bool = conn
                            .prepare(&format!("PRAGMA table_info({table})"))?
                            .query_map([], |r| r.get::<_, String>(1))?
                            .filter_map(|r| r.ok())
                            .any(|c| c == column);
                        if !exists {
                            conn.execute_batch(ddl)?;
                        }
                    }
                    conn.execute_batch(
                        "CREATE INDEX IF NOT EXISTS idx_blob_meta_sha
                            ON blob_meta(sha) WHERE deleted_at IS NULL;
                         CREATE INDEX IF NOT EXISTS idx_part_blob_sha
                            ON msg_part(blob_sha) WHERE blob_sha IS NOT NULL;
                         CREATE INDEX IF NOT EXISTS idx_space_entry_rev
                            ON space_entry(space, revision);",
                    )?;
                }
                other => {
                    bail!(
                        "database schema version {other} out of step for {SCHEMA_VERSION}; \
                 refuse to touch it (upgrade path runs through migrations)"
                    );
                }
            }
            let now: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
            conn.pragma_update(None, "user_version", now + 1)?;
            Ok(())
        })();
        match step {
            Ok(()) => conn.execute_batch("COMMIT;")?,
            Err(e) => {
                // Roll back so the database stays at the version it started
                // at; a half-applied step is worse than no step.
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(e);
            }
        }
    }
    Ok(())
}

/// v2→v3 message/part → msg/msg_part wire-shape migration (empty-table safe).
fn migrate_message_tables(conn: &Connection) -> Result<()> {
    let has_legacy: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM sqlite_master \
             WHERE type='table' AND name IN ('message','part')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if has_legacy {
        let msg_count: i64 = conn
            .query_row("SELECT count(*) FROM message", [], |r| r.get(0))
            .unwrap_or(0);
        let part_count: i64 = conn
            .query_row("SELECT count(*) FROM part", [], |r| r.get(0))
            .unwrap_or(0);
        if msg_count > 0 || part_count > 0 {
            bail!(
                "message-table migration refuses to drop {msg_count} messages/{part_count} parts; \
                 re-import instead"
            );
        }
        conn.execute_batch("DROP TABLE part; DROP TABLE message;")?;
    }
    // idempotent: skip create if msg already exists (partial migration)
    let has_new: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM sqlite_master WHERE type='table' AND name='msg'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if has_new {
        return Ok(());
    }
    conn.execute_batch(
        "CREATE TABLE msg (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
            role TEXT NOT NULL,
            seq INTEGER NOT NULL,
            time_created INTEGER NOT NULL,
            info TEXT NOT NULL
        ) STRICT;
        CREATE INDEX idx_msg_session ON msg(session_id, seq);
        CREATE INDEX idx_msg_page ON msg(session_id, time_created, id);
        CREATE TABLE msg_part (
            id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL REFERENCES msg(id) ON DELETE CASCADE,
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            type TEXT NOT NULL,
            byte_len INTEGER NOT NULL,
            inline TEXT,
            blob_sha TEXT
        ) STRICT;
        CREATE INDEX idx_part_msg ON msg_part(message_id, seq);
CREATE INDEX idx_part_session ON msg_part(session_id, seq);",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pragma;

    #[test]
    fn migrate_is_idempotent_and_strict() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap(); // second run: no-op
        // STRICT: wrong-typed write must fail
        let err = conn.execute(
            "INSERT INTO session (id, time_created, time_updated) VALUES (?, ?, ?)",
            rusqlite::params!["s1", "not-an-int", 1],
        );
        assert!(err.is_err(), "STRICT table must reject text in INTEGER");
        // index presence for the hot list query
        let plans: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT * FROM session ORDER BY time_updated DESC",
                [],
                |r| r.get(3),
            )
            .unwrap();
        assert!(plans.contains("idx_session_updated"), "got plan: {plans}");
    }

    #[test]
    fn version_mismatch_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        let err = migrate(&conn).unwrap_err();
        assert!(
            err.to_string().contains("99"),
            "message must name the version"
        );
    }
}

#[cfg(test)]
mod fts_m0 {
    use super::*;
    use crate::pragma;

    /// W1 lifecycle: trigram substring search over the part content stack —
    /// fresh-create shape, mid-word match, update reindex, FK-cascade cleanup
    /// (child triggers fire on FK cascade — proven live-in-RAM before build).
    #[test]
    fn part_search_lifecycle_trigram() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        let has: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name IN ('part_search','part_search_fts')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has, 2, "trigram stack on fresh create");
        let dead: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name IN ('search_doc','search_fts')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dead, 0, "dead title-search tables dropped");
        conn.execute_batch(
            "INSERT INTO session (id, project_id, directory, path, slug, title, version, time_created, time_updated) VALUES ('ses_1','global','/w','s','s','t','1',1,1);
             INSERT INTO msg (id, session_id, role, seq, time_created, info) VALUES ('m1','ses_1','user',1,1,'{}');
             INSERT INTO msg_part (id, message_id, session_id, seq, type, byte_len, inline, blob_sha)
             VALUES ('p1','m1','ses_1',1,'text',44,'{}',NULL);",
        )
        .unwrap();
        // v10 rowid contract: time_created(1) * 1048576 + slot(0) — the
        // part_search_rt trigger rejects anything else (proven: raw auto
        // rowids fail this test with "rowid/time mismatch").
        conn.execute(
            "INSERT INTO part_search (rowid, part_id, session_id, message_id, text)
             VALUES (1048576,'p1','ses_1','m1','{\"type\":\"text\",\"text\":\"the OCSERVE engine is fast\"}')",
            [],
        )
        .unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM part_search_fts WHERE part_search_fts MATCH '\"erve\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "mid-word substring match");
        conn.execute(
            "UPDATE part_search SET text='completely different zebra payload' WHERE part_id='p1'",
            [],
        )
        .unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM part_search_fts WHERE part_search_fts MATCH '\"zebra\"'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM part_search_fts WHERE part_search_fts MATCH '\"erve\"'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0,
            "update reindexed"
        );
        conn.execute("DELETE FROM msg WHERE id='m1'", []).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM part_search", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0,
            "FK cascade cleaned part_search (ad trigger path)"
        );
    }

    /// M0 experiment: contentless FTS5 (`content=''`) behavior on the BUNDLED build.
    /// The system sqlite 3.53.0 on this box fails to even construct it (vtable
    /// constructor failed). If bundled behaves the same, any contentless design
    /// is off the table; if it works, it's still only usable inside the main DB
    /// (ATTACH separately falsified). The test records which world we're in.
    #[test]
    fn contentless_fts_status_recorded() {
        let conn = Connection::open_in_memory().unwrap();
        let attempt = conn.execute_batch(
            "CREATE VIRTUAL TABLE cl USING fts5(content='', tokenize='unicode61');
             INSERT INTO cl(rowid, cl) VALUES(1, 'hello world');
             SELECT count(*) FROM cl WHERE cl MATCH 'hello';",
        );
        match &attempt {
            Ok(()) => {
                // println (not tracing): test binary has no subscriber
                println!(
                    "M0-FTS-CONTENTLESS: works on bundled {}",
                    rusqlite::version()
                );
            }
            Err(e) => {
                // Not a failure of ocserve: our schema never uses contentless.
                // Recorded so STORAGE.md §1 stays honest about the build.
                println!(
                    "M0-FTS-CONTENTLESS: unavailable on bundled {}: {e} (design does not rely on it)",
                    rusqlite::version()
                );
            }
        }
        // The design we DO use (external-content over a local projection) must
        // always construct, regardless of contentless availability:
        conn.execute_batch(
            "CREATE TABLE doc(id INTEGER PRIMARY KEY, t TEXT);
             CREATE VIRTUAL TABLE ft USING fts5(content='doc', content_rowid='id', t);",
        )
        .expect("external-content local must construct on bundled build");
        // If contentless works, its full lifecycle must too — otherwise record it:
        if attempt.is_ok() {
            conn.execute_batch("SELECT count(*) FROM cl WHERE cl MATCH 'hello';")
                .expect("contentless roundtrip");
        }
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;
    use crate::pragma;

    /// v1→v2 ALTER path: old DBs gain list columns without data loss.
    #[test]
    fn migrates_v1_to_v2_preserving_rows() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        // build a v1-shaped DB manually
        conn.execute_batch(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY, project_id TEXT NOT NULL DEFAULT 'global',
                slug TEXT NOT NULL DEFAULT '', directory TEXT NOT NULL DEFAULT '',
                parent_id TEXT, title TEXT NOT NULL DEFAULT '', version TEXT NOT NULL DEFAULT '1',
                time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                version_dirt INTEGER NOT NULL DEFAULT 0
            ) STRICT;
            INSERT INTO session (id, title, time_created, time_updated)
            VALUES ('ses_old', 'from v1', 100, 200);",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();

        migrate(&conn).unwrap();
        let ver: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        let (title, cost, tok): (String, f64, i64) = conn
            .query_row(
                "SELECT title, cost, tokens_input FROM session WHERE id='ses_old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(title, "from v1");
        assert_eq!(cost, 0.0);
        assert_eq!(tok, 0);
        // new columns exist and accept values
        conn.execute(
            "UPDATE session SET agent='build', model='{}', cost=1.5, tokens_input=42 WHERE id='ses_old'",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap(); // idempotent at v2
    }
}

#[cfg(test)]
mod sa_search {
    //! PERF-10X S-A: time-encoded rowids + fts early-termination rewrite.
    use super::*;
    use crate::SEARCH_MATCH_GLOBAL;
    use crate::{apply_ops, part_search_upsert_ops, pragma, search_parts};

    const SLOTS: i64 = 1 << 20;

    fn seed(conn: &Connection) {
        conn.execute_batch(
            "INSERT INTO session (id, project_id, directory, path, slug, title, version, time_created, time_updated) VALUES ('ses_1','global','/w','s','s','t','1',1,1);
             INSERT INTO msg (id, session_id, role, seq, time_created, info) VALUES ('m1','ses_1','user',1,100,'{}');
             INSERT INTO msg (id, session_id, role, seq, time_created, info) VALUES ('m2','ses_1','user',2,500,'{}');
             INSERT INTO msg (id, session_id, role, seq, time_created, info) VALUES ('m3','ses_1','user',3,200,'{}');
             INSERT INTO msg_part (id, message_id, session_id, seq, type, byte_len, inline, blob_sha) VALUES ('p1','m1','ses_1',1,'text',5,'{}',NULL);
             INSERT INTO msg_part (id, message_id, session_id, seq, type, byte_len, inline, blob_sha) VALUES ('p2','m2','ses_1',1,'text',5,'{}',NULL);
             INSERT INTO msg_part (id, message_id, session_id, seq, type, byte_len, inline, blob_sha) VALUES ('p3','m3','ses_1',1,'text',5,'{}',NULL);",
        )
        .unwrap();
    }

    fn upsert(conn: &Connection, part: &str, msg: &str, text: &str) {
        apply_ops(conn, &[part_search_upsert_ops(part, "ses_1", msg, text)]).unwrap();
    }

    /// Rowid = time*SLOTS + slot: same-ms increments, cross-ms disjoint,
    /// delete-gaps never collide (max+1 allocation), rt trigger enforces.
    #[test]
    // `time * SLOTS + 0` keeps the slot0 term explicit — the rowid
    // encoding documentation lives in these literals.
    #[allow(clippy::identity_op)]
    fn rowid_encoding_contract() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        seed(&conn);
        upsert(&conn, "p1", "m1", "needle alpha");
        upsert(&conn, "p2", "m2", "needle beta");
        upsert(&conn, "p3", "m3", "needle gamma");
        let rows: Vec<(String, i64)> = conn
            .prepare("SELECT part_id, rowid FROM part_search ORDER BY rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(
            rows,
            vec![
                ("p1".into(), 100 * SLOTS + 0),
                ("p3".into(), 200 * SLOTS + 0),
                ("p2".into(), 500 * SLOTS + 0),
            ],
            "rowid order == time order (insert order differs: p1,p2,p3)"
        );
        // gap: delete p3 (slot0 of its ms), reinsert another part in m3's ms
        conn.execute("DELETE FROM part_search WHERE part_id='p3'", [])
            .unwrap();
        conn.execute(
            "INSERT INTO msg_part (id, message_id, session_id, seq, type, byte_len, inline, blob_sha) VALUES ('p4','m3','ses_1',2,'text',5,'{}',NULL)",
            [],
        )
        .unwrap();
        upsert(&conn, "p4", "m3", "needle delta");
        let r: i64 = conn
            .query_row(
                "SELECT rowid FROM part_search WHERE part_id='p4'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        // max in range was 500's? no — m3 range only had slot0 (deleted) →
        // coalesce(max) over empty range = -1 → slot0. Re-insert lands slot0
        // because the range is empty again; either way it must be IN range.
        assert_eq!(r, 200 * SLOTS + 0, "empty-range realloc uses slot0");
        // invariant trigger: raw wrong-rowid insert is rejected loudly
        conn.execute(
            "INSERT INTO msg_part (id, message_id, session_id, seq, type, byte_len, inline, blob_sha) VALUES ('p9','m1','ses_1',9,'text',5,'{}',NULL)",
            [],
        )
        .unwrap();
        let err = conn.execute(
            "INSERT INTO part_search (rowid, part_id, session_id, message_id, text) VALUES (77,'p9','ses_1','m1','x')",
            [],
        );
        assert!(
            err.unwrap_err().to_string().contains("rowid/time mismatch"),
            "rt trigger must reject rowid outside the message's ms range"
        );
    }

    /// Manual: time the v9→v10 rebuild on a REAL (copied) db.
    /// OCSERVE_SA_TIMING_DB=/path/to/scratch.db cargo test -p ocserve-store \
    ///   sa_search::migration_timing_on_real_db -- --ignored --nocapture
    #[test]
    #[ignore = "manual: needs OCSERVE_SA_TIMING_DB (a disposable copy)"]
    fn migration_timing_on_real_db() {
        let path = std::env::var("OCSERVE_SA_TIMING_DB")
            .expect("set OCSERVE_SA_TIMING_DB to a DISPOSABLE db copy");
        let conn = pragma::open_writer(std::path::Path::new(&path)).expect("open_writer");
        let ver: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        if ver == SCHEMA_VERSION {
            println!("already v{SCHEMA_VERSION} — nothing to migrate");
            return;
        }
        let t = std::time::Instant::now();
        migrate(&conn).expect("migrate");
        println!("v{ver} -> v{SCHEMA_VERSION} migration: {:?}", t.elapsed());
        let n: i64 = conn
            .query_row("SELECT count(*) FROM part_search", [], |r| r.get(0))
            .unwrap();
        println!("part_search rows: {n}");
        let bad: i64 = conn
            .query_row(
                "SELECT count(*) FROM part_search ps WHERE (ps.rowid / 1048576) <> (SELECT time_created FROM msg WHERE id = ps.message_id)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bad, 0, "every rowid must encode its message's ms");
    }

    /// Quote-doubling inside the FTS phrase must survive (a no-op replace
    /// here turns every quote needle into an unterminated phrase → SQL
    /// error; the HTTP 200-only test passes vacuously under that bug, this
    /// one does not). Planted-cliff guard for the no_effect_replace class.
    #[test]
    fn quote_needle_never_errors() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        seed(&conn);
        upsert(
            &conn,
            "p1",
            "m1",
            r#"plain text with embedded "quotes" inside"#,
        );
        for needle in ["quotes", r#"embedded "q"#, r#""#, r#"a" OR "b"#] {
            let res = search_parts(&p, needle, None, 10, 0);
            assert!(res.is_ok(), "needle {needle:?} must not error: {res:?}");
        }
        let (hits, _) = search_parts(&p, r#"embedded "q"#, None, 10, 0).unwrap();
        assert_eq!(hits.len(), 1, "doubled quote still finds the phrase");
    }

    /// EQP control (mutation: re-shape search to the pre-S-A
    /// time-join+sort form → "USE TEMP B-TREE" reappears → this reds).
    #[test]
    fn global_match_plan_is_an_fts_walk_without_sort() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        seed(&conn);
        upsert(&conn, "p1", "m1", "needle one");
        upsert(&conn, "p2", "m2", "needle two");
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {SEARCH_MATCH_GLOBAL}"))
            .unwrap();
        let plan: String = stmt
            .query_map(rusqlite::params!["\"needle\"", 10_i64, 0_i64], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .filter_map(|r| r.ok())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(plan.contains("part_search_fts"), "plan: {plan}");
        assert!(
            !plan.contains("TEMP B-TREE"),
            "sort must be gone (E1 winner shape); plan: {plan}"
        );
    }

    /// EQP control (perf dive 2026-10-11): the scoped search must drive from
    /// the FTS virtual table (early-terminating walk) — the pre-fix shape
    /// walked the session index with a per-row EXISTS probe (measured
    /// 215,742 ms on the 56k-row live session; S3 = 5 ms on the same needle).
    /// Mutation: revert SEARCH_MATCH_SCOPED to the EXISTS shape → the plan
    /// loses `part_search_fts` FIRST and this reds.
    #[test]
    fn scoped_match_plan_is_an_fts_walk_not_a_session_scan() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        seed(&conn);
        upsert(&conn, "p1", "m1", "needle one");
        upsert(&conn, "p2", "m2", "needle two");
        let mut stmt = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                crate::SEARCH_MATCH_SCOPED
            ))
            .unwrap();
        let plan: String = stmt
            .query_map(
                rusqlite::params!["\"needle\"", "ses_x", 10_i64, 0_i64],
                |r| r.get::<_, String>(3),
            )
            .unwrap()
            .filter_map(|r| r.ok())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan.contains("VIRTUAL TABLE"),
            "scoped plan must drive from the fts vtab: {plan}"
        );
        assert!(
            plan.starts_with("SCAN f VIRTUAL TABLE") || plan.starts_with("SEARCH f"),
            "the fts walk must be the FIRST plan step (early termination): {plan}"
        );
        assert!(
            !plan.contains("EXISTS"),
            "per-row EXISTS probe shape must be gone: {plan}"
        );
        assert!(
            !plan.contains("TEMP B-TREE"),
            "no sort in the scoped shape: {plan}"
        );
    }

    /// A schema-advancing migration takes a restorable snapshot, on EVERY path.
    ///
    /// The snapshot used to live in `Writer::spawn`, so a `serve` boot — which
    /// migrates in `boot_checks` BEFORE constructing the writer — skipped it
    /// entirely (the writer then saw the already-current version). Nothing ran
    /// the backup for the one case it exists for. It now lives in `migrate`.
    #[test]
    fn migrate_takes_a_pre_migration_backup() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch("PRAGMA user_version = 19;").unwrap();
        migrate(&conn).unwrap();

        let safety = dir.path().join(".safety");
        let snapshot = safety.join("ocserve-pre-v19.db");
        assert!(
            snapshot.exists(),
            "the pre-migration snapshot must exist for a v19 DB"
        );
        let snap = rusqlite::Connection::open(&snapshot).unwrap();
        let v: i64 = snap
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, 19, "the snapshot is the pre-migration state");
    }

    /// A stored row with MALFORMED `info` JSON must not block v19→v20.
    ///
    /// `json_extract` RAISES on invalid JSON (verified on 3.53.0 and bundled
    /// 3.54.1 — it does not return NULL), so an unguarded generated column made
    /// `CREATE INDEX idx_msg_v2_type` abort and roll the step back: the server
    /// then could not boot at all, permanently, retrying every start. The
    /// importer copies legacy `data` verbatim and defaults `role` to "user" on a
    /// parse failure, so exactly this row is producible from a legacy import.
    #[test]
    fn v20_migration_survives_malformed_info_json() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        // Rewind the version and drop the derived column, simulating a v19 DB.
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_msg_v2_type;
             ALTER TABLE msg DROP COLUMN v2_type;
             INSERT INTO session (id, project_id, directory, path, slug, title, version, time_created, time_updated)
                 VALUES ('ses_bad','global','/w','s','s','t','1',1,1);
             INSERT INTO msg (id, session_id, role, seq, time_created, info)
                 VALUES ('msg_bad','ses_bad','user',1,1,'{not json');
             INSERT INTO msg (id, session_id, role, seq, time_created, info)
                 VALUES ('msg_ok','ses_bad','user',2,2,'{\"synthetic\":true}');
             PRAGMA user_version = 19;",
        )
        .unwrap();
        migrate(&conn).expect("v20 must migrate over a malformed row");
        let ver: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        // The malformed row classifies as `user` (guarded → NULL → ELSE), and
        // the well-formed synthetic row keeps its class.
        let bad: String = conn
            .query_row("SELECT v2_type FROM msg WHERE id='msg_bad'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let ok: String = conn
            .query_row("SELECT v2_type FROM msg WHERE id='msg_ok'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(bad, "user", "malformed JSON falls back to the role");
        assert_eq!(ok, "synthetic", "a valid marker still classifies");
    }

    /// v9→v10 migration preserves the recorded contract order exactly —
    /// including the case insert-order and time-order disagree (the whole
    /// point of the encoding). Pre-computed with the OLD SQL shape, compared
    /// against search_parts AFTER the rebuild.
    #[test]
    fn v9_migration_preserves_contract_order() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        // rewind to a v9-shaped part_search: auto rowids (insert order),
        // no session index, no rt trigger, no msg FK
        conn.execute_batch(
            "DROP TABLE part_search_fts;
             DROP TABLE part_search;
             CREATE TABLE part_search (
                 rowid      INTEGER PRIMARY KEY,
                 part_id    TEXT NOT NULL UNIQUE REFERENCES msg_part(id) ON DELETE CASCADE,
                 session_id TEXT NOT NULL,
                 message_id TEXT NOT NULL,
                 text       TEXT NOT NULL
             ) STRICT;
             CREATE VIRTUAL TABLE part_search_fts USING fts5(
                 text, content='part_search', content_rowid='rowid', tokenize='trigram'
             );
             CREATE TRIGGER part_search_ai AFTER INSERT ON part_search BEGIN
                 INSERT INTO part_search_fts(rowid, text) VALUES (new.rowid, new.text);
             END;
             CREATE TRIGGER part_search_ad AFTER DELETE ON part_search BEGIN
                 INSERT INTO part_search_fts(part_search_fts, rowid, text)
                 VALUES ('delete', old.rowid, old.text);
             END;
             CREATE TRIGGER part_search_au AFTER UPDATE ON part_search BEGIN
                 INSERT INTO part_search_fts(part_search_fts, rowid, text)
                 VALUES ('delete', old.rowid, old.text);
                 INSERT INTO part_search_fts(rowid, text) VALUES (new.rowid, new.text);
             END;",
        )
        .unwrap();
        seed(&conn); // parts p1(m1 t=100), p2(m2 t=500), p3(m3 t=200)
        upsert(&conn, "p1", "m1", "needle alpha");
        upsert(&conn, "p2", "m2", "needle beta");
        upsert(&conn, "p3", "m3", "needle gamma");
        // record expectation with the PRE-S-A contract SQL
        let expected: Vec<String> = conn
            .prepare(
                "SELECT ps.part_id FROM part_search ps JOIN msg m ON m.id = ps.message_id WHERE ps.rowid IN (SELECT rowid FROM part_search_fts WHERE part_search_fts MATCH '\"needle\"') ORDER BY m.time_created DESC, ps.rowid DESC",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(
            expected,
            vec!["p2", "p3", "p1"],
            "pre-migration contract order"
        );
        conn.pragma_update(None, "user_version", 9).unwrap();
        migrate(&conn).unwrap(); // runs arm9 → v10
        let ver: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        let (hits, trunc) = search_parts(&p, "needle", None, 10, 0).unwrap();
        let got: Vec<&str> = hits.iter().map(|h| h.part_id.as_str()).collect();
        assert_eq!(got, expected, "post-migration search order == contract");
        assert!(!trunc);
        // LIKE path (<3 chars uses it too) — same order guarantee
        let (hits, _) = search_parts(&p, "ne", None, 10, 0).unwrap();
        let got: Vec<&str> = hits.iter().map(|h| h.part_id.as_str()).collect();
        assert_eq!(got, expected, "LIKE fallback order == contract");
        // scoped path stays scoped + ordered
        let (hits, _) = search_parts(&p, "needle", Some("ses_1"), 10, 0).unwrap();
        assert_eq!(hits.len(), 3);
    }

    /// PERF-10X stmt/pragma audit: the fixture dbs had stat1=0 forever
    /// because optimize ran only in create_new (pre-DDL no-op) and the
    /// hourly tick needs 240 writes. Steady-state migrate() must leave
    /// planner stats behind AFTER data exists (docs: optimize=0x10002 at
    /// first open / after schema change). Negative control: skipping
    /// post_maintenance makes this red (planted 2026-10-07).
    #[test]
    fn steady_state_migrate_collects_planner_stats() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = super::super::pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap(); // arm0 + maintenance on empty tables
        // data (STRICT + FK + rt-trigger: rowid ms must equal msg time)
        conn.execute_batch(
            "INSERT INTO session (id, project_id, directory, path, slug, title, version, time_created, time_updated)
             VALUES ('ses_t','global','/w','s','s','t','1',1,1);
             INSERT INTO msg (id, session_id, role, seq, time_created, info)
             VALUES ('m1','ses_t','user',1,100,'{}');
             INSERT INTO msg_part (id, message_id, session_id, seq, type, byte_len, inline, blob_sha)
             VALUES ('p1','m1','ses_t',1,'text',4,'{}',NULL);
             INSERT INTO part_search (rowid, part_id, session_id, message_id, text)
             VALUES (104857600,'p1','ses_t','m1','needle text here');",
        )
        .unwrap();
        migrate(&conn).unwrap(); // steady-state path: post_maintenance runs
        let (n,): (i64,) = conn
            .query_row(
                "SELECT count(*) FROM sqlite_stat1 WHERE tbl='msg'",
                [],
                |r| Ok((r.get(0)?,)),
            )
            .unwrap();
        assert!(
            n >= 1,
            "optimize=0x10002 must analyze msg after data exists"
        );
        // stats must carry a row count > 0 for the populated table
        let stat: String = conn
            .query_row("SELECT stat FROM sqlite_stat1 WHERE tbl='msg'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let rows: i64 = stat
            .split_whitespace()
            .next()
            .and_then(|x| x.parse().ok())
            .unwrap_or(0);
        assert!(rows > 0, "stat1 rowcount for msg should be >0, got {stat}");
        // fts optimize ran without error and search still works
        let hits = crate::search_parts(&p, "needle", None, 10, 0).unwrap();
        assert_eq!(hits.0.len(), 1);
    }
}

#[cfg(test)]
mod v22_migration_tests {
    use super::*;
    use crate::pragma;

    /// v21 schedule rows (including the internal `in` tag) convert to
    /// automation rows with the same id/name/tz/due and a valid Trigger.
    #[test]
    fn v21_schedule_rows_convert_to_automation() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        // Simulate a v21 DB: drop v22 tables and recreate the legacy schedule.
        conn.execute_batch(
            "DROP TABLE automation;
             CREATE TABLE schedule (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
                name TEXT NOT NULL DEFAULT '', prompt TEXT NOT NULL,
                when_json TEXT NOT NULL, tz TEXT NOT NULL DEFAULT '',
                condition_json TEXT, ends_json TEXT,
                status TEXT NOT NULL DEFAULT 'active', next_due_ms INTEGER,
                ends_at_ms INTEGER, remaining_runs INTEGER,
                run_count INTEGER NOT NULL DEFAULT 0,
                time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                last_fired_at INTEGER, last_outcome TEXT,
                checks INTEGER NOT NULL DEFAULT 0,
                failures INTEGER NOT NULL DEFAULT 0,
                retry_at INTEGER, last_message_id TEXT
             ) STRICT;
             INSERT INTO session (id, project_id, directory, path, slug, title, version,
                time_created, time_updated)
                VALUES ('ses_old','global','/w','s','s','t','1',1,1);
             INSERT INTO schedule (id, session_id, name, prompt, when_json, tz, status,
                next_due_ms, run_count, time_created, time_updated)
                VALUES ('sch_1','ses_old','nightly','do it',
                        '{\"type\":\"in\",\"in\":\"10 minutes\"}',
                        'UTC','active',1790000000000,2,100,100);
             PRAGMA user_version = 21;",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let (id, name, trigger, status, runs): (String, String, String, String, i64) = conn
            .query_row(
                "SELECT id, name, trigger_json, status, run_count FROM automation",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(id, "sch_1");
        assert_eq!(name, "nightly");
        assert_eq!(status, "active");
        assert_eq!(runs, 2);
        let t: serde_json::Value = serde_json::from_str(&trigger).unwrap();
        assert_eq!(t["type"], "at", "internal `in` tag migrates to at");
        assert_eq!(t["at"], "in 10 minutes");
        let has_schedule: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='schedule'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_schedule, 0, "legacy table dropped");
    }
}

#[cfg(test)]
mod v21_bounds_migration_tests {
    use super::*;
    use crate::pragma;

    #[test]
    fn migration_preserves_bounds_and_marks_ended_done() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("bounds.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch(
            "DROP TABLE automation;
             CREATE TABLE schedule (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
                name TEXT NOT NULL DEFAULT '', prompt TEXT NOT NULL,
                when_json TEXT NOT NULL, tz TEXT NOT NULL DEFAULT '',
                condition_json TEXT, ends_json TEXT,
                status TEXT NOT NULL DEFAULT 'active', next_due_ms INTEGER,
                ends_at_ms INTEGER, remaining_runs INTEGER,
                run_count INTEGER NOT NULL DEFAULT 0,
                time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                last_fired_at INTEGER, last_outcome TEXT,
                checks INTEGER NOT NULL DEFAULT 0,
                failures INTEGER NOT NULL DEFAULT 0,
                retry_at INTEGER, last_message_id TEXT
             ) STRICT;
             INSERT INTO session (id, project_id, directory, path, slug, title, version,
                time_created, time_updated)
                VALUES ('ses_old','global','/w','s','s','t','1',1,1);
             INSERT INTO schedule (id, session_id, name, prompt, when_json, tz, status,
                next_due_ms, run_count, time_created, time_updated, ends_at_ms, remaining_runs)
                VALUES ('sch_live','ses_old','live','do it',
                        '{\"type\":\"every\",\"every\":\"1 hour\"}',
                        'UTC','active',4102444800000,0,100,100,NULL,3);
             INSERT INTO schedule (id, session_id, name, prompt, when_json, tz, status,
                next_due_ms, run_count, time_created, time_updated, ends_at_ms, remaining_runs)
                VALUES ('sch_done','ses_old','done','do it',
                        '{\"type\":\"every\",\"every\":\"1 hour\"}',
                        'UTC','active',1790000000000,1,100,100,1,1);
             PRAGMA user_version = 21;",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let (live_status, live_remaining, live_expires): (String, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT status, remaining_runs, expires_at FROM automation WHERE id='sch_live'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(live_status, "active");
        assert_eq!(live_remaining, Some(3), "remaining_runs carried");
        assert_eq!(live_expires, None);
        let (done_status, done_remaining, done_expires): (String, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT status, remaining_runs, expires_at FROM automation WHERE id='sch_done'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(done_status, "done", "ended schedule does not wake forever");
        assert_eq!(done_remaining, Some(1));
        assert_eq!(done_expires, Some(1), "ends_at_ms mapped to expires_at");
    }

    #[test]
    fn migration_rejects_corrupt_when_json_without_dropping_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("corrupt.db");
        let conn = pragma::create_new(&p).unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch(
            "DROP TABLE automation;
             CREATE TABLE schedule (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
                name TEXT NOT NULL DEFAULT '', prompt TEXT NOT NULL,
                when_json TEXT NOT NULL, tz TEXT NOT NULL DEFAULT '',
                condition_json TEXT, ends_json TEXT,
                status TEXT NOT NULL DEFAULT 'active', next_due_ms INTEGER,
                ends_at_ms INTEGER, remaining_runs INTEGER,
                run_count INTEGER NOT NULL DEFAULT 0,
                time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                last_fired_at INTEGER, last_outcome TEXT,
                checks INTEGER NOT NULL DEFAULT 0,
                failures INTEGER NOT NULL DEFAULT 0,
                retry_at INTEGER, last_message_id TEXT
             ) STRICT;
             INSERT INTO session (id, project_id, directory, path, slug, title, version,
                time_created, time_updated)
                VALUES ('ses_old','global','/w','s','s','t','1',1,1);
             INSERT INTO schedule (id, session_id, name, prompt, when_json, tz, status,
                next_due_ms, run_count, time_created, time_updated)
                VALUES ('sch_bad','ses_old','bad','do it','{not-json','UTC','active',1,0,100,100);
             PRAGMA user_version = 21;",
        )
        .unwrap();
        assert!(
            migrate(&conn).is_err(),
            "corrupt when_json aborts migration"
        );
        let count: i64 = conn
            .query_row("SELECT count(*) FROM schedule", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "corrupt row did not get silently dropped");
    }
}
