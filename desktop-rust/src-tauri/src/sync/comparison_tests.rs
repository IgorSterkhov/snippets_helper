use super::*;

fn conflict() -> Value {
    json!({"accepted_uuids":{},"rejected_uuids":{},"conflicts":[{"table":"shortcuts","uuid":"snippet","resolution":"server_wins","server_updated_at":"2026-11-29T12:00:00"}]})
}
fn wire(value: &str) -> Value {
    json!({"uuid":"snippet","name":"snippet","value":value,"description":"","links":"[]","obsidian_note":"","is_pinned":false,"pinned_sort_order":0,"updated_at":"2026-11-29T12:01:00","is_deleted":false})
}

async fn live_fixture() -> (Arc<Mutex<Connection>>, i64, String) {
    let db = database();
    let mut first = Controlled::new("", "");
    first.push_response = Some(conflict());
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(first),
        Mode::PushOnly,
    )
    .await
    .unwrap_err();
    let page =
        crate::sync::comparison::read_scoped(&db.lock().unwrap(), "test", None, None, None, false)
            .unwrap();
    (
        db,
        page["rows"][0]["id"].as_i64().unwrap(),
        page["context"].as_str().unwrap().into(),
    )
}

fn fresh_net(row: Value, kind: &str) -> Controlled {
    let mut net = Controlled::new("", "");
    net.pull = json!({"changes":{(kind):[row]},"server_time":"2026-11-30T00:05:00"});
    net
}

#[tokio::test]
async fn resolution_accept_archives_exact_preimage_restores_once_as_new_and_never_pushes() {
    use crate::sync::{live_comparison as live, resolution};
    let (db, id, ctx) = live_fixture().await;
    let net = fresh_net(wire("accepted 🌱"), "shortcuts");
    db.lock().unwrap().execute_batch("INSERT INTO sync_comparison_identity SELECT 'peer',generation,profile,endpoint,ca_hash,account,'peer-epoch' FROM sync_comparison_identity WHERE computer_id='test';
        INSERT INTO sync_comparison_identity SELECT 'isolated',generation,profile,endpoint,ca_hash,'another','other-epoch' FROM sync_comparison_identity WHERE computer_id='test';").unwrap();
    let checked = live::fetch_with(&db, "test", id, &ctx, &net).await.unwrap();
    let proof = checked["proof"].as_str().unwrap();
    let accepted = live::accept_with(&db, "test", id, &ctx, proof, &net)
        .await
        .unwrap();
    let ctx2 = accepted["context"].as_str().unwrap();
    assert_ne!(ctx2, ctx);
    let c = db.lock().unwrap();
    let archive = accepted["archive_id"].as_i64().unwrap();
    let epoch_of = |peer: &str| {
        c.query_row(
            "SELECT epoch FROM sync_comparison_identity WHERE computer_id=?1",
            [peer],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_ne!(epoch_of("peer"), "peer-epoch");
    assert_eq!(epoch_of("isolated"), "other-epoch");
    assert!(resolution::restore(&c, "test", id, &ctx, archive).is_err());
    let copy = resolution::restore(&c, "test", id, ctx2, archive).unwrap();
    let copy2 = resolution::restore(&c, "test", id, ctx2, archive).unwrap();
    assert_eq!(copy["uuid"], copy2["uuid"]);
    assert_ne!(copy["uuid"], "snippet");
    let val = |u: &str| {
        c.query_row(
            "SELECT value,sync_status,user_id FROM shortcuts WHERE uuid=?1",
            [u],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap()
    };
    assert_eq!(
        val("snippet"),
        ("accepted 🌱".into(), "synced".into(), "account".into())
    );
    assert_eq!(
        val(copy["uuid"].as_str().unwrap()),
        ("A".into(), "pending".into(), "account".into())
    );
    let history =
        crate::sync::comparison::read_scoped(&c, "test", Some(id), None, Some(ctx2), false)
            .unwrap();
    assert_eq!(history["paused"], false);
    assert_eq!(history["archives"][0]["restored"], true);
    assert_eq!(
        queries::get_setting(&c, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
    assert!(!net
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|p| p.0 == "/v1/sync/push"));
}

#[tokio::test]
async fn resolution_recovery_survives_restart_and_rejects_another_verified_account() {
    use crate::sync::{live_comparison as live, resolution};
    let (fixture,id,ctx)=live_fixture().await;
    let dir=tempfile::tempdir().unwrap();
    let file=dir.path().join("fixture.db");
    fixture.lock().unwrap().execute("VACUUM INTO ?1",[file.to_str().unwrap()]).unwrap();
    let db=Mutex::new(Connection::open(&file).unwrap());
    run_migrations(&db.lock().unwrap()).unwrap();
    let net=fresh_net(wire("from server"),"shortcuts");
    let viewed=live::fetch_with(&db,"test",id,&ctx,&net).await.unwrap();
    let result=live::accept_with(&db,"test",id,&ctx,viewed["proof"].as_str().unwrap(),&net).await.unwrap();
    let archive=result["archive_id"].as_i64().unwrap();
    drop(db);
    let c=Connection::open(file).unwrap();
    run_migrations(&c).unwrap();
    let session=Session::capture(&c,"test").unwrap();
    let other=crate::sync::comparison::witness(&c,&session,"someone-else",result["context"].as_str()).unwrap();
    assert!(resolution::restore(&c,"test",id,&other,archive).is_err());
    let own=crate::sync::comparison::witness(&c,&session,"account",Some(&other)).unwrap();
    assert_eq!(resolution::restore(&c,"test",id,&own,archive).unwrap()["created"],true);
}

#[tokio::test]
async fn resolution_refuses_changed_either_side_or_failed_archive_and_keeps_hold() {
    use crate::sync::live_comparison as live;
    for reason in ["local", "remote", "archive", "final commit gate"] {
        let (db, id, ctx) = live_fixture().await;
        let net = fresh_net(wire("reviewed"), "shortcuts");
        let shown = live::fetch_with(&db, "test", id, &ctx, &net).await.unwrap();
        let mut row = wire("reviewed");
        match reason {
            "local"=>{db.lock().unwrap().execute("UPDATE shortcuts SET value='edited later'",[]).unwrap();},
            "remote"=>row["value"]=json!("unseen"),
            "archive"=>db.lock().unwrap().execute_batch("CREATE TRIGGER fail_archive BEFORE INSERT ON sync_resolution_archives BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap(),
            _=>db.lock().unwrap().execute_batch("CREATE TRIGGER fail_final BEFORE UPDATE OF epoch ON sync_comparison_identity BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap()
        }
        let result = live::accept_with(
            &db,
            "test",
            id,
            &ctx,
            shown["proof"].as_str().unwrap(),
            &fresh_net(row, "shortcuts"),
        )
        .await;
        assert!(result.is_err(), "{reason}");
        let c = db.lock().unwrap();
        assert_eq!(
            c.query_row(
                "SELECT epoch FROM sync_comparison_identity WHERE computer_id='test'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            ctx
        );
        assert_eq!(
            c.query_row(
                "SELECT value FROM shortcuts WHERE uuid='snippet' AND sync_status='pending'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            if reason == "local" {
                "edited later"
            } else {
                "A"
            }
        );
        assert_eq!(
            c.query_row("SELECT count(*) FROM sync_resolution_archives", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            0
        );
        assert_eq!(
            c.query_row("SELECT count(*) FROM sync_comparison_holds", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}

#[tokio::test]
async fn resolution_note_requires_safe_both_folder_paths_and_recovers_after_original_disappears() {
    use crate::sync::{live_comparison as live, resolution};
    let (db, _, ctx) = live_fixture().await;
    let (note, folder, id) = {
        let c = db.lock().unwrap();
        let f = queries::create_note_folder(&c, "Work", 0, None).unwrap();
        let n = queries::create_note(&c, f.id.unwrap(), "Agenda", "local 🔒").unwrap();
        c.execute(
            "UPDATE note_folders SET user_id='account' WHERE uuid=?1",
            [&f.uuid],
        )
        .unwrap();
        c.execute(
            "UPDATE notes SET user_id='account' WHERE uuid=?1",
            [&n.uuid],
        )
        .unwrap();
        c.execute("INSERT INTO sync_comparisons(scope,kind,record_uuid,label,local_at,local_status) SELECT scope,'notes',?1,'Agenda','yesterday','saved' FROM sync_comparisons LIMIT 1",[&n.uuid]).unwrap();
        let id = c.last_insert_rowid();
        c.execute("INSERT INTO sync_comparison_holds VALUES(?1)", [id])
            .unwrap();
        (n.uuid, f.uuid, id)
    };
    let row = json!({"uuid":note,"title":"Server","content":"agreed","folder_uuid":folder,"created_at":"2026-11-01T12:00:00","updated_at":"2026-11-30T12:00:00","is_deleted":false,"is_pinned":0,"pinned_sort_order":0});
    let mut net = fresh_net(row, "notes");
    let f = json!({"uuid":folder,"id":999,"parent_id":null,"is_deleted":false});
    net.pull["changes"]["note_folders"] = json!([f.clone()]);
    let shown = live::fetch_with(&db, "test", id, &ctx, &net).await.unwrap();
    let proof = shown["proof"].as_str().unwrap();
    // The ordinary desktop folder codec still applies numeric parent_id.
    // Matching only the wire path's UUIDs would leave the adopted note
    // stranded during the very next normal pull.
    {
        let c = db.lock().unwrap();
        let p = queries::create_note_folder(&c, "Root", 0, None).unwrap();
        c.execute(
            "UPDATE note_folders SET user_id='account' WHERE uuid=?1",
            [&p.uuid],
        )
        .unwrap();
        c.execute(
            "UPDATE note_folders SET parent_id=?1 WHERE uuid=?2",
            rusqlite::params![p.id, folder],
        )
        .unwrap();
        net.pull["changes"]["note_folders"] = json!([
            {"uuid":folder,"id":999,"parent_id":990001,"is_deleted":false},
            {"uuid":p.uuid,"id":990001,"parent_id":null,"is_deleted":false}]);
    }
    assert!(live::fetch_with(&db, "test", id, &ctx, &net).await.unwrap()["proof"].is_null());
    db.lock()
        .unwrap()
        .execute(
            "UPDATE note_folders SET parent_id=NULL WHERE uuid=?1",
            [&folder],
        )
        .unwrap();
    net.pull["changes"]["note_folders"] = json!([f.clone()]);
    net.pull["changes"]["note_folders"][0]["is_deleted"] = json!(true);
    assert!(live::accept_with(&db, "test", id, &ctx, proof, &net)
        .await
        .is_err());
    net.pull["changes"]["note_folders"][0] = f;
    db.lock()
        .unwrap()
        .execute(
            "UPDATE note_folders SET user_id='another' WHERE uuid=?1",
            [&folder],
        )
        .unwrap();
    assert!(live::fetch_with(&db, "test", id, &ctx, &net).await.is_err());
    db.lock()
        .unwrap()
        .execute(
            "UPDATE note_folders SET user_id='account' WHERE uuid=?1",
            [&folder],
        )
        .unwrap();
    let accepted = live::accept_with(&db, "test", id, &ctx, proof, &net)
        .await
        .unwrap();
    let c = db.lock().unwrap();
    assert_eq!(
        c.query_row("SELECT updated_at FROM notes WHERE uuid=?1", [&note], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "2026-11-30 12:00:00"
    );
    c.execute("DELETE FROM notes WHERE uuid=?1", [note])
        .unwrap();
    c.execute("DELETE FROM note_folders WHERE uuid=?1", [folder])
        .unwrap();
    c.execute_batch("CREATE TRIGGER fail_restore BEFORE UPDATE OF restored_uuid ON sync_resolution_archives BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    assert!(resolution::restore(
        &c,
        "test",
        id,
        accepted["context"].as_str().unwrap(),
        accepted["archive_id"].as_i64().unwrap()
    )
    .is_err());
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM note_folders WHERE name='Recovered notes'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM notes WHERE title LIKE '%(recovered)'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    c.execute_batch("DROP TRIGGER fail_restore").unwrap();
    let restored = resolution::restore(
        &c,
        "test",
        id,
        accepted["context"].as_str().unwrap(),
        accepted["archive_id"].as_i64().unwrap(),
    )
    .unwrap();
    let fields:(String,String,String)=c.query_row("SELECT n.content,n.user_id,f.user_id FROM notes n JOIN note_folders f ON n.folder_id=f.id WHERE n.uuid=?1",[restored["uuid"].as_str().unwrap()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(
        fields,
        ("local 🔒".into(), "account".into(), "account".into())
    );
}

#[tokio::test]
async fn resolution_late_sync_before_adoption_cannot_reapply_or_advance() {
    use crate::sync::live_comparison as live;
    let (db, id, ctx) = live_fixture().await;
    let mut old = Controlled::new("/v1/sync/pull", "");
    old.pull = fresh_net(wire("outdated"), "shortcuts").pull;
    let old = Arc::new(old);
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        old.clone(),
        Mode::FullPull,
    ));
    old.entered.notified().await;
    let net = fresh_net(wire("latest"), "shortcuts");
    let shown = live::fetch_with(&db, "test", id, &ctx, &net).await.unwrap();
    live::accept_with(
        &db,
        "test",
        id,
        &ctx,
        shown["proof"].as_str().unwrap(),
        &net,
    )
    .await
    .unwrap();
    old.release.notify_one();
    assert!(job.await.unwrap().is_err());
    let c = db.lock().unwrap();
    assert_eq!(
        c.query_row(
            "SELECT value FROM shortcuts WHERE uuid='snippet'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "latest"
    );
    assert_eq!(
        queries::get_setting(&c, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
}

#[tokio::test]
async fn live_comparison_verified_switch_invalidates_history_even_if_hold_disappeared() {
    let (db, id, ctx) = live_fixture().await;
    let mut n = Controlled::new("/v1/auth/me", "");
    n.account = "another";
    let net = Arc::new(n);
    let job = tokio::spawn({
        let db = db.clone();
        let ctx = ctx.clone();
        let n = net.clone();
        async move { crate::sync::live_comparison::fetch_with(&db, "test", id, &ctx, n.as_ref()).await }
    });
    net.entered.notified().await;
    db.lock()
        .unwrap()
        .execute(
            "DELETE FROM sync_comparison_holds WHERE comparison_id=?1",
            [id],
        )
        .unwrap();
    net.release.notify_one();
    assert!(job.await.unwrap().is_err());
    assert!(crate::sync::comparison::read_scoped(
        &db.lock().unwrap(),
        "test",
        Some(id),
        None,
        Some(&ctx),
        false
    )
    .is_err());
}

#[tokio::test]
async fn live_comparison_reads_only_the_selected_current_pair_without_syncing() {
    let (db, id, context) = live_fixture().await;
    let mut fake = Controlled::new("/v1/sync/pull", "");
    let mut server = wire("fresh on server");
    server["unreviewed_field"] = json!("private-extra");
    fake.pull = json!({"changes":{"shortcuts":[server,{"uuid":"other","value":"private-unrelated"}]},"server_time":"2026-11-30T00:00:05"});
    let fake = Arc::new(fake);
    let job = tokio::spawn({
        let db = db.clone();
        let f = fake.clone();
        let context = context.clone();
        async move {
            crate::sync::live_comparison::fetch_with(&db, "test", id, &context, f.as_ref()).await
        }
    });
    fake.entered.notified().await;
    db.lock()
        .unwrap()
        .execute(
            "UPDATE shortcuts SET value='latest saved' WHERE uuid='snippet'",
            [],
        )
        .unwrap();
    fake.release.notify_one();
    let shown = job.await.unwrap().unwrap();
    assert_eq!(shown["local"]["value"], "latest saved");
    assert_eq!(shown["remote"]["value"], "fresh on server");
    assert!(!shown.to_string().contains("private-"));
    let calls = fake.calls.lock().unwrap();
    assert!(calls
        .iter()
        .all(|(p, _)| matches!(*p, "/v1/auth/me" | "/v1/sync/pull")));
    assert_eq!(
        calls.iter().find(|c| c.0 == "/v1/sync/pull").unwrap().1,
        Some(json!({"last_sync_at":null}))
    );
    let c = db.lock().unwrap();
    assert_eq!(
        queries::get_setting(&c, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
    let original =
        crate::sync::comparison::read_scoped(&c, "test", Some(id), None, Some(&context), false)
            .unwrap();
    assert_eq!(original["paused"], true);
    assert_eq!(original["local"]["value"], "A");
    assert_eq!(original["remote_status"], "not_observed");
}

#[tokio::test]
async fn live_comparison_rejects_stale_context_and_foreign_or_duplicate_rows() {
    let (db, id, context) = live_fixture().await;
    for (account, rows) in [
        ("other", vec![wire("secret")]),
        ("account", vec![wire("dup"), wire("dup2")]),
        (
            "account",
            vec![{
                let mut r = wire("foreign");
                r["user_id"] = json!("other");
                r
            }],
        ),
    ]
    .into_iter()
    .rev()
    {
        let mut fake = Controlled::new("", "");
        fake.account = account;
        fake.pull = json!({"changes":{"shortcuts":rows},"server_time":"2026-11-30T00:00:05"});
        assert!(
            crate::sync::live_comparison::fetch_with(&db, "test", id, &context, &fake)
                .await
                .is_err()
        );
        if account == "other" {
            assert!(!fake
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.0 == "/v1/sync/pull"));
        }
    }
    let f = Controlled::new("", "");
    assert!(
        crate::sync::live_comparison::fetch_with(&db, "test", id, "wrong", &f)
            .await
            .is_err()
    );
    assert!(f.calls.lock().unwrap().is_empty());
    assert!(crate::sync::comparison::read_scoped(
        &db.lock().unwrap(),
        "test",
        Some(id),
        None,
        Some(&context),
        false
    )
    .is_err());
}

#[tokio::test]
async fn live_comparison_missing_is_not_a_tombstone_and_oversize_is_not_empty_text() {
    let (db, id, context) = live_fixture().await;
    let mut f = Controlled::new("", "");
    f.pull = json!({"changes":{},"server_time":"2026-11-30T00:00:05"});
    let get = |f| {
        let db = db.clone();
        let ctx = context.clone();
        async move {
            crate::sync::live_comparison::fetch_with(&db, "test", id, &ctx, &f)
                .await
                .unwrap()
        }
    };
    let missing = get(f).await;
    assert_eq!(missing["remote_status"], "not_returned");
    assert!(missing["remote"].is_null());
    let mut tomb = wire("preserved text");
    tomb["is_deleted"] = json!(true);
    let mut f = Controlled::new("", "");
    f.pull = json!({"changes":{"shortcuts":[tomb]},"server_time":"2026-11-30T00:00:05"});
    db.lock()
        .unwrap()
        .execute(
            "UPDATE shortcuts SET value=?1 WHERE uuid='snippet'",
            ["🌱".repeat(140_000)],
        )
        .unwrap();
    let shown = get(f).await;
    assert_eq!(shown["local_status"], "oversize");
    assert!(shown["local"].is_null());
    assert_eq!(shown["remote"]["is_deleted"], true);
}

#[tokio::test]
async fn live_comparison_cannot_finish_after_hold_or_account_changes_in_flight() {
    for change in ["release hold", "switch account", "clear owner"] {
        let (db, id, context) = live_fixture().await;
        let mut fake = Controlled::new("/v1/sync/pull", "");
        fake.pull = json!({"changes":{"shortcuts":[wire("sensitive")]},"server_time":"2026-11-30T00:00:05"});
        let f = Arc::new(fake);
        let job = tokio::spawn({
            let db = db.clone();
            let f = f.clone();
            async move {
                crate::sync::live_comparison::fetch_with(&db, "test", id, &context, f.as_ref())
                    .await
            }
        });
        f.entered.notified().await;
        {
            let c = db.lock().unwrap();
            match change {
                "release hold" => {
                    c.execute(
                        "DELETE FROM sync_comparison_holds WHERE comparison_id=?1",
                        [id],
                    )
                    .unwrap();
                }
                "clear owner" => {
                    c.execute("UPDATE shortcuts SET user_id='' WHERE uuid='snippet'", [])
                        .unwrap();
                }
                _ => queries::set_setting(&c, "test", "sync_api_key", "other-key").unwrap(),
            }
        }
        f.release.notify_one();
        assert!(job.await.unwrap().is_err(), "{change}");
    }
}

#[tokio::test]
async fn comparison_hold_publication_accepts_a_verified_initial_owner_after_push_without_echo() {
    let db = database();
    let uuid = uuid::Uuid::new_v4().to_string();
    db.lock()
        .unwrap()
        .execute(
            "UPDATE shortcuts SET uuid=?1,user_id='' WHERE uuid='snippet'",
            [&uuid],
        )
        .unwrap();
    let report = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(Controlled::new("", "")),
        Mode::Report {
            full: false,
            required: Some(("shortcuts", uuid.clone())),
        },
    )
    .await
    .unwrap();
    let mut c = db.lock().unwrap();
    assert!(crate::sync::publication::admit(
        &mut c,
        "test",
        "shortcut",
        &uuid,
        report["publication_guard"].as_str()
    )
    .is_ok());
}

#[tokio::test]
async fn comparison_hold_publication_rechecks_state_at_admission_and_scopes_the_proof() {
    let db = database();
    let info = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(Controlled::new("", "")),
        Mode::Report {
            full: false,
            required: Some(("shortcuts", "snippet".into())),
        },
    )
    .await
    .unwrap();
    let proof = info["publication_guard"].as_str().unwrap();
    let mut c = db.lock().unwrap();
    let mut check = |table: &str, u: &str| {
        crate::sync::publication::admit(&mut c, "test", table, u, Some(proof)).is_ok()
    };
    assert!(check("shortcut", "snippet"));
    assert!(!check("note", "snippet"));
    assert!(!check("shortcut", "different"));
    c.execute(
        "UPDATE shortcuts SET value='edited after preflight' WHERE uuid='snippet'",
        [],
    )
    .unwrap();
    assert!(
        crate::sync::publication::admit(&mut c, "test", "shortcut", "snippet", Some(proof))
            .is_err()
    );
    c.execute("UPDATE shortcuts SET value='A' WHERE uuid='snippet'", [])
        .unwrap();
    queries::set_setting(&c, "test", "sync_api_key", "other key").unwrap();
    assert!(
        crate::sync::publication::admit(&mut c, "test", "shortcut", "snippet", Some(proof))
            .is_err()
    );
}

#[tokio::test]
async fn comparison_hold_rejects_a_cycle_hiding_a_note_but_applies_a_sibling() {
    let db = database();
    let (a, b, n) = {
        let c = db.lock().unwrap();
        let a = queries::create_note_folder(&c, "root", 0, None).unwrap();
        let b = queries::create_note_folder(&c, "child", 0, a.id).unwrap();
        let n = queries::create_note(&c, b.id.unwrap(), "held", "visible").unwrap();
        c.execute("UPDATE note_folders SET sync_status='synced'", [])
            .unwrap();
        (a, b, n)
    };
    let mut fake = Controlled::new("", "");
    fake.push_response = Some(
        json!({"accepted_uuids":{"shortcuts":["snippet"]},"rejected_uuids":{},"conflicts":[{"table":"notes","uuid":n.uuid,"resolution":"server_wins","server_updated_at":"2026-11-29T12:00:00"}]}),
    );
    fake.pull = json!({"changes":{"note_folders":[{"uuid":a.uuid,"name":"cycle","parent_id":b.id,"sort_order":0,"updated_at":"2099-01-01","is_deleted":false},{"uuid":"independent","name":"sibling","sort_order":0,"parent_id":null,"updated_at":"2099-01-01","is_deleted":false}]},"server_time":"later"});
    let _ = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(fake),
        Mode::PushPull,
    )
    .await;
    let c = db.lock().unwrap();
    assert_eq!(
        c.query_row(
            "SELECT parent_id FROM note_folders WHERE uuid=?1",
            [a.uuid],
            |r| r.get::<_, Option<i64>>(0)
        )
        .unwrap(),
        None
    );
    assert_eq!(
        c.query_row(
            "SELECT name FROM note_folders WHERE uuid='independent'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "sibling"
    );
    assert_eq!(
        queries::get_setting(&c, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
}

#[tokio::test]
async fn comparison_hold_report_counts_only_accepted_and_allows_only_independent_publication() {
    let db = database();
    db.lock().unwrap().execute("INSERT INTO shortcuts(uuid,name,value,user_id,sync_status,updated_at) VALUES('sibling','sibling','ok','account','pending','2026-01-01')",[]).unwrap();
    let mut first = Controlled::new("", "");
    let mut ack = conflict();
    ack["accepted_uuids"] = json!({"shortcuts":["sibling"]});
    first.push_response = Some(ack);
    let result = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(first),
        Mode::Report {
            full: false,
            required: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(result["paused"], 1);
    assert_eq!(result["push"]["total"], 1);
    assert_eq!(
        queries::get_setting(&db.lock().unwrap(), "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("new-cursor")
    );
    for (uuid, allowed) in [("snippet", false), ("sibling", true), ("absent", false)] {
        let outcome = run(
            Arc::new(Coordinator::new()),
            db.clone(),
            Arc::new(Controlled::new("", "")),
            Mode::Report {
                full: false,
                required: Some(("shortcuts", uuid.into())),
            },
        )
        .await;
        assert_eq!(outcome.is_ok(), allowed, "{uuid}: {outcome:?}");
    }
}

#[tokio::test]
async fn comparison_hold_only_new_evidence_activates_an_old_observation() {
    let db = database();
    {
        let c = db.lock().unwrap();
        let scope =
            crate::sync::comparison::scope(&Session::capture(&c, "test").unwrap(), "account");
        c.execute("INSERT INTO sync_comparisons(scope,kind,record_uuid,label,local_at,local_status,local_json) VALUES(?1,'shortcuts','snippet','old','before','saved','{\"value\":\"original\"}')",[scope]).unwrap();
    }
    let clean = Arc::new(Controlled::new("", ""));
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        clean,
        Mode::PushOnly,
    )
    .await
    .unwrap();
    {
        let c = db.lock().unwrap();
        assert_eq!(
            crate::sync::comparison::read(&c, "test", None, None).unwrap()[0]["paused"],
            false
        );
        c.execute(
            "UPDATE shortcuts SET sync_status='pending',value='second' WHERE uuid='snippet'",
            [],
        )
        .unwrap();
    }
    let mut first = Controlled::new("", "");
    first.push_response = Some(conflict());
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(first),
        Mode::PushOnly,
    )
    .await
    .unwrap_err();
    let c = db.lock().unwrap();
    let list = crate::sync::comparison::read(&c, "test", None, None).unwrap();
    let item = crate::sync::comparison::read(&c, "test", list[0]["id"].as_i64(), None).unwrap();
    assert_eq!(item["paused"], true);
    assert_eq!(item["local"]["value"], "original");
}

#[tokio::test]
async fn comparison_hold_prevents_late_delete_receipts_and_keeps_unrelated_ack() {
    let db = database();
    let (f, n) = {
        let c = db.lock().unwrap();
        let f = queries::create_note_folder(&c, "Remove", 0, None).unwrap();
        let n = queries::create_note(&c, f.id.unwrap(), "Protected", "Original").unwrap();
        queries::delete_note_folder(&c, f.id.unwrap()).unwrap();
        (f.uuid, n.uuid)
    };
    let late = Arc::new(Controlled::new("/v1/sync/push", ""));
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        late.clone(),
        Mode::PushOnly,
    ));
    late.entered.notified().await;
    let mut other = Controlled::new("", "");
    other.push_response = Some(
        json!({"accepted_uuids":{"note_folders":[f],"shortcuts":["snippet"]},"rejected_uuids":{},"conflicts":[{"table":"notes","uuid":n,"resolution":"server_wins","server_updated_at":"2026-11-29T12:00:00"}]}),
    );
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(other),
        Mode::PushOnly,
    )
    .await
    .unwrap_err();
    late.release.notify_one();
    let _ = job.await.unwrap();
    let _ = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(Controlled::new("", "")),
        Mode::PushOnly,
    )
    .await;
    let c = db.lock().unwrap();
    assert_eq!(
        c.query_row("SELECT count(*) FROM sync_note_delete_receipts", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap(),
        0
    );
    assert_eq!(
        c.query_row(
            "SELECT content FROM notes WHERE uuid=?1 AND sync_status='deleted'",
            [n],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "Original"
    );
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM note_folders WHERE uuid=?1",
            [f],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        c.query_row(
            "SELECT sync_status FROM shortcuts WHERE uuid='snippet'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "synced"
    );
}

#[tokio::test]
async fn comparison_hold_survives_restart_and_does_not_freeze_other_records_or_clear_pages() {
    let db = database();
    let mut first = Controlled::new("", "");
    first.push_response = Some(conflict());
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(first),
        Mode::PushOnly,
    )
    .await
    .unwrap_err();
    let file = tempfile::NamedTempFile::new().unwrap();
    {
        let mut c = db.lock().unwrap();
        c.execute("VACUUM INTO ?1", [file.path().to_str().unwrap()])
            .unwrap();
        *c = Connection::open(file.path()).unwrap();
        c.execute(
            "UPDATE shortcuts SET value='new local' WHERE uuid='snippet'",
            [],
        )
        .unwrap();
        c.execute("INSERT INTO shortcuts(uuid,name,value,user_id,sync_status,updated_at) VALUES('sibling','sibling','send me','account','pending','2026-01-01 00:00:01')",[]).unwrap();
    }
    let mut mixed = Controlled::new("", "");
    let mut independent = wire("download me");
    independent["uuid"] = json!("independent");
    independent["name"] = json!("independent");
    mixed.pull =
        json!({"changes":{"shortcuts":[wire("remote"),independent]},"server_time":"mixed"});
    let mixed = Arc::new(mixed);
    let result = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        mixed.clone(),
        Mode::FullPull,
    )
    .await;
    let sent = mixed
        .calls
        .lock()
        .unwrap()
        .iter()
        .find(|c| c.0 == "/v1/sync/push")
        .unwrap()
        .1
        .clone()
        .unwrap();
    assert_eq!(
        sent["changes"]["shortcuts"].as_array().unwrap().len(),
        1,
        "retry sent the held record"
    );
    assert_eq!(sent["changes"]["shortcuts"][0]["uuid"], "sibling");
    assert!(result.unwrap_err().contains("paused"));
    {
        let c = db.lock().unwrap();
        for (u, v, s) in [
            ("snippet", "new local", "pending"),
            ("sibling", "send me", "synced"),
            ("independent", "download me", "synced"),
        ] {
            let actual = c
                .query_row(
                    "SELECT value,sync_status FROM shortcuts WHERE uuid=?1",
                    [u],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .unwrap();
            assert_eq!(actual, (v.to_owned(), s.to_owned()));
        }
        assert_eq!(
            queries::get_setting(&c, "test", "last_sync_at")
                .unwrap()
                .as_deref(),
            Some("old-cursor")
        );
        let list = crate::sync::comparison::read(&c, "test", None, None).unwrap();
        assert_eq!(list[0]["paused"], true);
        let item = crate::sync::comparison::read(&c, "test", list[0]["id"].as_i64(), None).unwrap();
        assert_eq!(item["paused"], true);
        assert_eq!(item["local"]["value"], "A");
        assert_eq!(item["remote"]["value"], "remote");
    }
    let clear = Arc::new(Controlled::new("", ""));
    let _ = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        clear.clone(),
        Mode::PushPull,
    )
    .await;
    let _ = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        clear.clone(),
        Mode::PushOnly,
    )
    .await;
    assert!(!clear
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.0 == "/v1/sync/push"));
    assert_eq!(
        queries::get_setting(&db.lock().unwrap(), "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("new-cursor")
    );
}

#[tokio::test]
async fn comparison_hold_discards_an_older_accepted_ack() {
    let db = database();
    let late = Arc::new(Controlled::new("/v1/sync/push", ""));
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        late.clone(),
        Mode::PushOnly,
    ));
    late.entered.notified().await;
    let mut other = Controlled::new("", "");
    other.push_response = Some(conflict());
    run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(other),
        Mode::PushOnly,
    )
    .await
    .unwrap_err();
    late.release.notify_one();
    let _ = job.await.unwrap();
    let c = db.lock().unwrap();
    assert_eq!(
        c.query_row(
            "SELECT sync_status FROM shortcuts WHERE uuid='snippet'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "pending"
    );
}

#[tokio::test]
async fn comparison_hold_blocks_only_destructive_ancestors_including_witnessed_and_proposed_moves()
{
    let db = database();
    let (outer, inner, other, target, remote_parent, note) = {
        let c = db.lock().unwrap();
        let a = queries::create_note_folder(&c, "outer", 0, None).unwrap();
        let b = queries::create_note_folder(&c, "inner", 0, a.id).unwrap();
        let d = queries::create_note_folder(&c, "independent", 0, None).unwrap();
        let t = queries::create_note_folder(&c, "target", 0, None).unwrap();
        let r = queries::create_note_folder(&c, "remote parent", 0, None).unwrap();
        let n = queries::create_note(&c, b.id.unwrap(), "held", "don't lose").unwrap();
        c.execute("UPDATE note_folders SET sync_status='synced'", [])
            .unwrap();
        (a, b, d, t, r, n)
    };
    let folder_wire = |f: &crate::db::models::NoteFolder, deleted: bool, parent: Option<i64>| json!({"uuid":f.uuid,"name":f.name,"sort_order":0,"parent_id":parent,"updated_at":"2099-01-01 00:00:00","is_deleted":deleted});
    let mut first = Controlled::new("", "");
    first.push_response = Some(
        json!({"accepted_uuids":{"shortcuts":["snippet"]},"rejected_uuids":{},"conflicts":[{"table":"notes","uuid":note.uuid,"resolution":"server_wins","server_updated_at":"2026-11-29T12:00:00"}]}),
    );
    first.pull = json!({"changes":{"notes":[{"uuid":note.uuid,"folder_uuid":inner.uuid,"content":"server","updated_at":"2099-01-01"}],
        "note_folders":[folder_wire(&outer,true,None),folder_wire(&other,true,None),
            folder_wire(&inner,false,remote_parent.id),folder_wire(&remote_parent,true,None)]},"server_time":"mixed"});
    let _ = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(first),
        Mode::PushPull,
    )
    .await;
    {
        let c = db.lock().unwrap();
        for (f, deleted) in [(&outer, false), (&other, true), (&remote_parent, false)] {
            assert_eq!(
                c.query_row(
                    "SELECT sync_status='deleted' FROM note_folders WHERE uuid=?1",
                    [&f.uuid],
                    |r| r.get::<_, bool>(0)
                )
                .unwrap(),
                deleted,
                "{}",
                f.name
            );
        }
        c.execute(
            "UPDATE notes SET folder_id=?1 WHERE uuid=?2",
            rusqlite::params![target.id, note.uuid],
        )
        .unwrap();
        c.execute(
            "UPDATE note_folders SET sync_status='deleted' WHERE uuid=?1",
            [&inner.uuid],
        )
        .unwrap();
    }
    let next = Arc::new(Controlled::new("", ""));
    let _ = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        next.clone(),
        Mode::PushOnly,
    )
    .await;
    assert!(next
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|(p, b)| *p != "/v1/sync/push"
            || !b.as_ref().unwrap()["changes"]["note_folders"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|r| r["uuid"] == inner.uuid)));
    assert_eq!(
        db.lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM note_folders WHERE uuid=?1",
                [&inner.uuid],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
}
#[tokio::test]
async fn comparison_records_first_observed_pair_using_the_current_saved_edit() {
    let db = database();
    let mut fake = Controlled::new("/v1/sync/push", "");
    fake.push_response = Some(conflict());
    fake.pull = json!({"changes":{"shortcuts":[wire("На сервере 🌱")]},"server_time":"later"});
    let transport = Arc::new(fake);
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        transport.clone(),
        Mode::PushPull,
    ));
    transport.entered.notified().await;
    db.lock()
        .unwrap()
        .execute(
            "UPDATE shortcuts SET value='Новая правка 🌲' WHERE uuid='snippet'",
            [],
        )
        .unwrap();
    transport.release.notify_one();
    assert!(job.await.unwrap().is_err());
    let c = db.lock().unwrap();
    let (local, remote): (String, String) = c
        .query_row(
            "SELECT local_json,remote_json FROM sync_comparisons WHERE record_uuid='snippet'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&local).unwrap()["value"],
        "Новая правка 🌲"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&remote).unwrap()["value"],
        "На сервере 🌱"
    );
    assert_eq!(
        queries::get_setting(&c, "test", "last_sync_at")
            .unwrap()
            .as_deref(),
        Some("old-cursor")
    );
}

#[tokio::test]
async fn comparison_foreign_conflicted_row_is_not_saved_after_omission() {
    let db = database();
    let mut fake = Controlled::new("", "");
    fake.push_response = Some(conflict());
    let mut row = wire("private");
    row["user_id"] = json!("other-account");
    fake.pull = json!({"changes":{"shortcuts":[row]},"server_time":"later"});
    let result = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(fake),
        Mode::PushPull,
    )
    .await
    .unwrap_err();
    assert!(result.contains("account conflict"), "{result}");
    assert_eq!(
        db.lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM sync_comparisons WHERE remote_json IS NOT NULL",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn comparison_missing_remote_survives_restart_and_cannot_cross_accounts() {
    use crate::sync::comparison::read;
    let db = database();
    let mut fake = Controlled::new("", "");
    fake.push_response = Some(conflict());
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(fake),
        Mode::PushOnly
    )
    .await
    .is_err());
    let file = tempfile::NamedTempFile::new().unwrap();
    let id = {
        let mut c = db.lock().unwrap();
        c.execute("VACUUM INTO ?1", [file.path().to_str().unwrap()])
            .unwrap();
        *c = Connection::open(file.path()).unwrap();
        let list = read(&c, "test", None, None).unwrap();
        assert_eq!(list[0]["remote_status"], "not_observed");
        assert!(list[0].get("local").is_none());
        let id = list[0]["id"].as_i64().unwrap();
        assert_eq!(
            read(&c, "test", Some(id), None).unwrap()["local"]["value"],
            "A"
        );
        queries::set_setting(&c, "test", "sync_api_key", "different").unwrap();
        queries::set_setting(&c, "test", "sync_user_id", "account").unwrap();
        assert!(read(&c, "test", Some(id), None).is_err());
        id
    };
    let mut other = Controlled::new("", "");
    other.account = "other-account";
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(other),
        Mode::PushOnly
    )
    .await
    .is_err());
    {
        let c = db.lock().unwrap();
        assert_eq!(read(&c, "test", None, None).unwrap(), json!([]));
        assert!(read(&c, "test", Some(id), None).is_err());
    }
    let mut back = Controlled::new("", "");
    back.push_response = Some(conflict());
    back.pull = json!({"changes":{"shortcuts":[wire("Observed later")]},"server_time":"later"});
    let _ = run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(back),
        Mode::PushPull,
    )
    .await;
    let c = db.lock().unwrap();
    assert_eq!(
        read(&c, "test", Some(id), None).unwrap()["remote"]["value"],
        "Observed later"
    );
}

#[tokio::test]
async fn comparison_record_remains_immutable_and_oversize_is_not_an_empty_version() {
    let db = database();
    for value in ["🌲".repeat(140_000), "small subsequent body".into()] {
        let mut fake = Controlled::new("", "");
        fake.push_response = Some(conflict());
        fake.pull = json!({"changes":{"shortcuts":[wire(&value)]},"server_time":"later"});
        let _ = run(
            Arc::new(Coordinator::new()),
            db.clone(),
            Arc::new(fake),
            Mode::PushPull,
        )
        .await;
        db.lock()
            .unwrap()
            .execute(
                "UPDATE shortcuts SET value='later local edit' WHERE uuid='snippet'",
                [],
            )
            .unwrap();
    }
    let c = db.lock().unwrap();
    let list = crate::sync::comparison::read(&c, "test", None, None).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    let item = crate::sync::comparison::read(&c, "test", list[0]["id"].as_i64(), None).unwrap();
    assert_eq!(item["remote_status"], "oversize");
    assert!(item["remote"].is_null());
    assert_eq!(item["local"]["value"], "A");
}

#[tokio::test]
async fn comparison_rejection_without_version_evidence_does_not_create_an_entry() {
    let db = database();
    let mut fake = Controlled::new("", "");
    fake.push_response = Some(
        json!({"accepted_uuids":{},"rejected_uuids":{"shortcuts":["snippet"]},"conflicts":[]}),
    );
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(fake),
        Mode::PushOnly
    )
    .await
    .is_err());
    assert_eq!(
        crate::sync::comparison::read(&db.lock().unwrap(), "test", None, None).unwrap(),
        json!([])
    );
}

#[tokio::test]
async fn comparison_late_pull_from_superseded_identity_cannot_apply_or_record() {
    let db = database();
    let mut old = Controlled::new("/v1/sync/pull", "");
    old.push_response = Some(conflict());
    old.pull = json!({"changes":{"shortcuts":[wire("wrong after identity change")]},"server_time":"later"});
    let old = Arc::new(old);
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        old.clone(),
        Mode::PushPull,
    ));
    old.entered.notified().await;
    let mut new_account = Controlled::new("", "");
    new_account.account = "new-account";
    assert!(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        Arc::new(new_account),
        Mode::PushOnly
    )
    .await
    .is_err());
    old.release.notify_one();
    assert!(job.await.unwrap().is_err());
    let c = db.lock().unwrap();
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM sync_comparisons WHERE remote_json IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn comparison_conservative_pull_fence_is_not_evidence_of_different_text() {
    let db = database();
    let mut fake = Controlled::new("/v1/sync/pull", "");
    let mut row = wire("A");
    row["name"] = json!("snippet");
    row["updated_at"] = json!("2026-01-01T00:00:01");
    fake.pull = json!({"changes":{"shortcuts":[row]},"server_time":"later"});
    let fake = Arc::new(fake);
    let job = tokio::spawn(run(
        Arc::new(Coordinator::new()),
        db.clone(),
        fake.clone(),
        Mode::PushPull,
    ));
    fake.entered.notified().await;
    db.lock()
        .unwrap()
        .execute(
            "UPDATE shortcuts SET sync_status='pending' WHERE uuid='snippet'",
            [],
        )
        .unwrap();
    fake.release.notify_one();
    assert!(job.await.unwrap().is_err());
    assert_eq!(
        crate::sync::comparison::read(&db.lock().unwrap(), "test", None, None).unwrap(),
        json!([])
    );
}
