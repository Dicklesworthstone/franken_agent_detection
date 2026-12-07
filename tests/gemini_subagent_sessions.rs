//! Native Gemini delegated histories through the public connector APIs.
//!
//! Producer: google-gemini/gemini-cli@d2d10b90a3213704c77c31b58cbb5669cfdadecd,
//! packages/core/src/services/chatRecordingService.ts (storage and replay),
//! chatRecordingTypes.ts (messages/usage), utils/fileUtils.ts (filename encoding)
//! and agents/local-executor.ts (agent ID and top-level parent ownership).
#![cfg(feature = "connectors")]

use std::fs::{self, File, FileTimes};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::token_extraction::{TokenDataSource, extract_tokens_for_agent};
use franken_agent_detection::{
    AgentDetectOptions, Connector, DiscoveredSourceFile, DiscoveredSourceRole, GeminiConnector,
    NormalizedConversation, Origin, Platform, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks, detect_installed_agents,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const PARENT: &str = "7cda8188-6efa-4133-96d5-b88b86e72551";
const AGENT: &str = "5cba9177-50fa-4152-96d5-a85b86e72552";

fn header(agent: &str) -> Value {
    json!({
        "sessionId": agent, "projectHash": "native-project", "kind": "subagent",
        "startTime": "2026-11-20T10:00:00Z", "lastUpdated": "2026-11-20T10:00:05Z",
        "directories": ["/home/worker/repo", "/home/worker/shared"],
    })
}

fn message(id: &str, kind: &str, text: &str) -> Value {
    json!({
        "id": id, "type": kind, "content": text,
        "timestamp": "2026-11-20T10:00:01Z",
    })
}

fn records(agent: &str) -> Vec<Value> {
    vec![
        header(agent),
        message("prompt", "user", "Find the missing parser"),
        message("reply", "gemini", "The delegated analysis"),
    ]
}

fn write_records(path: &Path, records: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = File::create(path).unwrap();
    for record in records {
        writeln!(file, "{record}").unwrap();
    }
}

struct Fixture {
    home: TempDir,
    runtime: PathBuf,
    project: PathBuf,
    chats: PathBuf,
    child: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = TempDir::new().unwrap();
        let runtime = home.path().join(".gemini");
        let project = runtime.join("tmp/native-project");
        let chats = project.join("chats");
        let child = chats.join(PARENT).join(format!("{AGENT}.jsonl"));
        write_records(&child, &records(AGENT));
        Self {
            home,
            runtime,
            project,
            chats,
            child,
        }
    }

    fn context(&self, scope: &Path) -> ScanContext {
        ScanContext::with_roots(
            self.home.path().join("unused-state"),
            vec![ScanRoot::remote(
                scope.to_path_buf(),
                Origin::remote_with_host("gemini-delegation", "worker"),
                Some(Platform::Linux),
            )],
            None,
        )
    }

    fn main(&self) -> PathBuf {
        let main = self.chats.join("session-2026-11-20T10-00-7cda8188.jsonl");
        let mut main_header = header(PARENT);
        main_header["kind"] = "main".into();
        write_records(
            &main,
            &[main_header, message("main", "user", "Main session only")],
        );
        main
    }
}

fn scan_all_routes(ctx: &ScanContext) -> Vec<NormalizedConversation> {
    let connector = GeminiConnector::new();
    let discovered = connector.discover_source_files(ctx).unwrap();
    let collected = connector.scan(ctx).unwrap();
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&streamed).unwrap(),
        serde_json::to_value(&collected).unwrap()
    );
    let mut visited = Vec::new();
    let mut completed = Vec::new();
    let mut bounded = Vec::new();
    connector
        .scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                    visited.push(source.clone());
                    true
                }),
                on_source_complete: Some(&mut |completion: &SourceCompletion| {
                    assert_eq!(completion.conversations_emitted, 1);
                    assert!(completion.required_sidecars.is_empty());
                    completed.push(completion.source.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                bounded.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(discovered, visited);
    assert_eq!(discovered, completed);
    assert_eq!(
        serde_json::to_value(&bounded).unwrap(),
        serde_json::to_value(&collected).unwrap()
    );
    for source in &discovered {
        assert_eq!(source.provider_slug, "gemini");
        assert_eq!(source.role, DiscoveredSourceRole::PrimarySessionLog);
        assert!(source.required_for_reconstruction);
        assert!(source.size_bytes.is_some());
        assert!(source.modified_at_ms.is_some());
    }
    collected
}

#[test]
fn native_delegated_histories_work_at_every_scope_without_a_main_session() {
    let fixture = Fixture::new();
    for scope in [
        fixture.home.path().to_path_buf(),
        fixture.runtime.clone(),
        fixture.runtime.join("tmp"),
        fixture.project.clone(),
        fixture.chats.clone(),
        fixture.child.parent().unwrap().to_path_buf(),
        fixture.child.clone(),
    ] {
        let ctx = fixture.context(&scope);
        let conversations = scan_all_routes(&ctx);
        assert_eq!(conversations.len(), 1, "scope={scope:?}");
        let conversation = &conversations[0];
        assert_eq!(
            conversation.external_id.as_deref(),
            Some(format!("subagent:[\"{PARENT}\",\"{AGENT}\"]").as_str())
        );
        assert_eq!(conversation.source_path, fixture.child);
        assert_eq!(conversation.metadata["kind"], "subagent");
        assert_eq!(conversation.metadata["format"], "subagent-jsonl");
        assert_eq!(conversation.metadata["parent_session_id"], PARENT);
        assert_eq!(conversation.metadata["agent_id"], AGENT);
        assert_eq!(conversation.metadata["project_hash"], "native-project");
        assert_eq!(
            conversation.metadata["directories"],
            json!(["/home/worker/repo", "/home/worker/shared"])
        );
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new("/home/worker/repo"))
        );
        assert_eq!(
            conversation.title.as_deref(),
            Some("Find the missing parser")
        );
        assert_eq!(conversation.messages.len(), 2);
        for source in GeminiConnector::new().discover_source_files(&ctx).unwrap() {
            assert_eq!(source.origin, ctx.scan_roots[0].origin);
            assert_eq!(source.platform, Some(Platform::Linux));
        }
    }
}

#[test]
fn parent_and_delegated_sessions_remain_independent_with_replayed_tools_and_usage() {
    let fixture = Fixture::new();
    let main = fixture.main();
    let mut draft = message("reply", "gemini", "obsolete draft");
    draft["tokens"] = json!({"input": 9999, "output": 9999, "total": 19998});
    let mut answer = message("reply", "gemini", "Final delegated result");
    answer["model"] = "gemini-2.5-pro".into();
    answer["thoughts"] = json!([{"subject": "Inspect", "description": "Check native storage"}]);
    answer["tokens"] =
        json!({"input": 100, "output": 20, "cached": 30, "thoughts": 5, "tool": 0, "total": 125});
    answer["toolCalls"] = json!([{"id":"read", "name":"read_file", "args":{"path":"src/lib.rs"}, "result":[{"text":"old tool output"}]}]);
    write_records(
        &fixture.child,
        &[
            header(AGENT),
            message("prompt", "user", "Find the missing parser"),
            draft,
            answer,
            json!({"$patch":{"id":"reply","toolCalls":[{"id":"read","result":[{"functionResponse":{"name":"read_file","response":{"output":"Native source found"}}}]}]}}),
            message("discard", "gemini", "discarded branch"),
            json!({"$rewindTo":"discard"}),
        ],
    );
    let conversations = scan_all_routes(&fixture.context(&fixture.runtime));
    assert_eq!(conversations.len(), 2);
    let parent = conversations
        .iter()
        .find(|conversation| conversation.source_path == main)
        .unwrap();
    assert_eq!(parent.external_id.as_deref(), Some(PARENT));
    assert_eq!(parent.messages.len(), 1);
    let child = conversations
        .iter()
        .find(|conversation| conversation.source_path == fixture.child)
        .unwrap();
    assert_eq!(child.messages.len(), 2);
    let reply = &child.messages[1];
    assert_eq!(reply.idx, 1);
    assert!(
        reply
            .content
            .contains("[Thinking] Inspect\nCheck native storage")
    );
    assert!(reply.content.contains("Final delegated result"));
    assert!(reply.content.contains("Native source found"));
    assert!(!reply.content.contains("old tool output"));
    assert_eq!(reply.invocations.len(), 1);
    assert_eq!(reply.invocations[0].name, "read_file");
    let usage = extract_tokens_for_agent("gemini", &reply.extra, &reply.content, &reply.role);
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.model_name.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(usage.total_tokens(), Some(125));
}

#[test]
fn exact_watch_roots_win_overlap_once_and_keep_workspace_rewrites() {
    let fixture = Fixture::new();
    fixture.main();
    let other = fixture
        .chats
        .join("another-parent")
        .join(format!("{AGENT}.jsonl"));
    write_records(&other, &records(AGENT));
    let selected = ScanRoot::remote(
        fixture.child.clone(),
        Origin::remote("selected-worker"),
        Some(Platform::Linux),
    )
    .with_rewrite("/home/worker", "/mounted/worker");
    let mut ctx = fixture.context(&fixture.runtime);
    ctx.scan_roots.push(selected.clone());
    ctx.scan_roots.push(ScanRoot::local(
        fixture.child.parent().unwrap().to_path_buf(),
    ));
    let conversations = scan_all_routes(&ctx);
    assert_eq!(conversations.len(), 3);
    let sources = GeminiConnector::new().discover_source_files(&ctx).unwrap();
    let selected_source = sources
        .iter()
        .find(|source| source.source_path == fixture.child)
        .unwrap();
    assert_eq!(selected_source.origin, selected.origin);
    assert_eq!(selected_source.scan_root, fixture.child);
    let child = conversations
        .iter()
        .find(|conversation| conversation.source_path == fixture.child)
        .unwrap();
    assert_eq!(
        child.workspace.as_deref(),
        Some(Path::new("/mounted/worker/repo"))
    );
    assert_eq!(
        child.metadata["cass"]["workspace_original"],
        "/home/worker/repo"
    );
    let exact = scan_all_routes(&fixture.context(&fixture.child));
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].external_id, child.external_id);
    assert_ne!(
        exact[0].external_id,
        conversations
            .iter()
            .find(|conversation| conversation.source_path == other)
            .unwrap()
            .external_id
    );
}

#[test]
fn native_filename_encoding_preserves_raw_agent_identity_without_delimiter_collisions() {
    let fixture = Fixture::new();
    fs::remove_file(&fixture.child).unwrap();
    let agent = "review/\"🚀";
    let path = fixture.chats.join(PARENT).join("review____.jsonl");
    write_records(&path, &records(agent));
    let conversations = scan_all_routes(&fixture.context(&path));
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].metadata["agent_id"], agent);
    assert_eq!(
        conversations[0].external_id,
        Some(format!(
            "subagent:{}",
            serde_json::to_string(&(PARENT, agent)).unwrap()
        ))
    );
}

#[test]
fn rejected_subagent_headers_and_identity_changes_emit_no_partial_history_or_receipt() {
    let fixture = Fixture::new();
    let good = records(AGENT);
    let mut cases = Vec::new();
    for (field, value) in [
        ("kind", json!("main")),
        ("kind", Value::Null),
        ("sessionId", json!("another-agent")),
        ("sessionId", json!("")),
        ("projectHash", Value::Null),
        ("projectHash", json!("")),
    ] {
        let mut bad = good.clone();
        bad[0][field] = value;
        cases.push(bad);
    }
    cases.push(vec![good[1].clone(), good[0].clone(), good[2].clone()]);
    cases.push(vec![json!({"$set": header(AGENT)}), good[1].clone()]);
    for (field, value) in [
        ("sessionId", json!("different")),
        ("kind", json!("main")),
        ("projectHash", json!("other")),
    ] {
        let mut changed = good.clone();
        let mut fields = json!({});
        fields[field] = value;
        changed.push(json!({"$set": fields}));
        cases.push(changed);
    }
    let mut mixed = good.clone();
    mixed.push(header("foreign"));
    cases.push(mixed);
    for discriminator in ["id", "$patch", "$rewindTo"] {
        for foreign_id in [Value::Null, json!("foreign-agent")] {
            let mut malformed = good.clone();
            let mut fields = json!({"kind": "subagent", "sessionId": foreign_id});
            fields[discriminator] = Value::Null;
            malformed.push(fields);
            cases.push(malformed);
        }
    }
    for (index, records) in cases.iter().enumerate() {
        write_records(&fixture.child, records);
        let mut emitted = 0;
        let mut completed = 0;
        GeminiConnector::new()
            .scan_with_source_boundaries(
                &fixture.context(&fixture.child),
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |_| {
                        completed += 1;
                        Ok(())
                    }),
                },
                &mut |_| {
                    emitted += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!((emitted, completed), (0, 0), "case={index}");
    }
    fs::write(
        &fixture.child,
        format!("broken header\n{}\n{}\n", good[0], good[1]),
    )
    .unwrap();
    assert!(
        GeminiConnector::new()
            .scan(&fixture.context(&fixture.child))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn parentless_or_unrelated_files_do_not_become_delegated_histories() {
    let fixture = Fixture::new();
    let data = records(AGENT);
    for relative in [
        format!("{AGENT}.jsonl"),
        format!("{PARENT}/nested/{AGENT}.jsonl"),
        format!("{PARENT}/{AGENT}.json"),
        format!("{PARENT}/{AGENT}.jsonl.bak"),
    ] {
        let path = fixture.chats.join(relative);
        write_records(&path, &data);
        let ctx = fixture.context(&path);
        assert!(
            GeminiConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty()
        );
        assert!(GeminiConnector::new().scan(&ctx).unwrap().is_empty());
    }
    // Previously admitted session-*.jsonl exports retain their identity even
    // when their metadata labels the session as delegated.
    let legacy_export = fixture.chats.join("session-delegated-export.jsonl");
    write_records(&legacy_export, &data);
    let exported = scan_all_routes(&fixture.context(&legacy_export));
    assert_eq!(exported.len(), 1);
    assert_eq!(exported[0].external_id.as_deref(), Some(AGENT));
    let missing = fixture.child.with_file_name("missing-agent.jsonl");
    assert!(
        GeminiConnector::new()
            .scan(&fixture.context(&missing))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn source_times_refresh_only_the_changed_child_but_keep_its_full_history() {
    let fixture = Fixture::new();
    let main = fixture.main();
    File::options()
        .write(true)
        .open(&main)
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1)))
        .unwrap();
    let mut ctx = fixture.context(&fixture.runtime);
    ctx.since_ts = Some(5000);
    let conversations = scan_all_routes(&ctx);
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, fixture.child);
    assert_eq!(conversations[0].messages.len(), 2);
}

#[test]
fn changed_or_skipped_subagents_never_receive_stale_completion() {
    for (should_read, change_during_delivery) in [(false, false), (true, false), (true, true)] {
        let fixture = Fixture::new();
        let mut emitted = 0;
        let mut completed = 0;
        let result = GeminiConnector::new().scan_with_source_boundaries(
            &fixture.context(&fixture.child),
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    if !change_during_delivery {
                        fs::remove_file(&fixture.child).unwrap();
                    }
                    should_read
                }),
                on_source_complete: Some(&mut |_| {
                    completed += 1;
                    Ok(())
                }),
            },
            &mut |_| {
                emitted += 1;
                if change_during_delivery {
                    fs::remove_file(&fixture.child).unwrap();
                }
                Ok(())
            },
        );
        assert_eq!(result.is_err(), should_read);
        assert_eq!(emitted, usize::from(change_during_delivery));
        assert_eq!(completed, 0);
    }
}

#[test]
fn gemini_subagent_environment_child() {
    let Some(scope) = std::env::var_os("FAD_GEMINI_SUBAGENT_SCOPE") else {
        return;
    };
    let expected: usize = std::env::var("FAD_GEMINI_SUBAGENT_COUNT")
        .unwrap()
        .parse()
        .unwrap();
    let scope = PathBuf::from(scope);
    let ctx = ScanContext::local_default(scope.clone(), None);
    assert_eq!(scan_all_routes(&ctx).len(), expected);
    if std::env::var("FAD_GEMINI_SUBAGENT_DETECT").as_deref() == Ok("1") {
        let report = detect_installed_agents(&AgentDetectOptions {
            only_connectors: Some(vec!["gemini".into()]),
            ..AgentDetectOptions::default()
        })
        .unwrap();
        assert_eq!(report.summary.detected_count, 1);
        assert_eq!(
            report.installed_agents[0].root_paths,
            vec![scope.display().to_string()]
        );
    }
}

#[test]
fn subagent_opt_out_exclusions_and_exact_home_override_are_consistent() {
    let fixture = Fixture::new();
    fixture.main();
    for (scope, skip, excluded, expected, detect) in [
        (&fixture.runtime, "1", PathBuf::new(), 1, false),
        (&fixture.runtime, " TrUe ", PathBuf::new(), 1, false),
        (&fixture.runtime, "yes", PathBuf::new(), 1, false),
        (&fixture.runtime, "0", fixture.child.clone(), 1, false),
        (
            &fixture.runtime,
            "false",
            fixture.child.parent().unwrap().to_path_buf(),
            1,
            false,
        ),
        (&fixture.child, "1", PathBuf::new(), 0, false),
        (&fixture.child, "0", PathBuf::new(), 1, true),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "gemini_subagent_environment_child",
                "--nocapture",
            ])
            .env("FAD_GEMINI_SUBAGENT_SCOPE", scope)
            .env("FAD_GEMINI_SUBAGENT_COUNT", expected.to_string())
            .env("CASS_SKIP_SUBAGENTS", skip)
            .env("CASS_EXCLUDE_PATHS", excluded)
            .env("GEMINI_HOME", scope)
            .env("FAD_GEMINI_SUBAGENT_DETECT", if detect { "1" } else { "" })
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "scope={scope:?} skip={skip}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn exact_roots_reject_symlinked_agent_files_and_owning_directories() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let outside = fixture.home.path().join("outside.jsonl");
    fs::rename(&fixture.child, &outside).unwrap();
    symlink(&outside, &fixture.child).unwrap();
    for scope in [&fixture.runtime, &fixture.child] {
        assert!(scan_all_routes(&fixture.context(scope)).is_empty());
    }
    fs::remove_file(&fixture.child).unwrap();
    fs::rename(&outside, &fixture.child).unwrap();
    let parent = fixture.child.parent().unwrap();
    let moved_parent = fixture.home.path().join("outside-parent");
    fs::rename(parent, &moved_parent).unwrap();
    symlink(&moved_parent, parent).unwrap();
    for scope in [&fixture.runtime, parent, &fixture.child] {
        assert!(scan_all_routes(&fixture.context(scope)).is_empty());
    }
}

#[cfg(unix)]
#[test]
fn aliased_project_roots_do_not_duplicate_delegated_history_or_receipts() {
    let fixture = Fixture::new();
    let alias = fixture.home.path().join("project-alias");
    std::os::unix::fs::symlink(&fixture.project, &alias).unwrap();
    let mut ctx = fixture.context(&fixture.project);
    ctx.scan_roots.push(ScanRoot::local(alias));
    assert_eq!(scan_all_routes(&ctx).len(), 1);
}

fn write_runtime_session(home: &Path, store: &str, id: &str) -> PathBuf {
    let path = home
        .join(store)
        .join("project/chats")
        .join(format!("session-{id}.jsonl"));
    write_records(
        &path,
        &[
            json!({"sessionId":id, "projectHash":"project", "kind":"main"}),
            message("question", "user", id),
        ],
    );
    path
}

#[test]
fn gemini_runtime_store_child() {
    let Some(expected) = std::env::var_os("FAD_GEMINI_RUNTIME_EXPECT") else {
        return;
    };
    let scope = PathBuf::from(std::env::var_os("FAD_GEMINI_RUNTIME_WORK").unwrap());
    let ctx = ScanContext::local_default(scope, None);
    let mut ids: Vec<_> = scan_all_routes(&ctx)
        .into_iter()
        .map(|c| c.external_id.unwrap())
        .collect();
    ids.sort();
    assert_eq!(ids.join(","), expected.to_str().unwrap());
    let report = detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec!["gemini".into()]),
        include_undetected: true,
        ..AgentDetectOptions::default()
    })
    .unwrap();
    let entry = &report.installed_agents[0];
    assert_eq!(entry.detected, !ids.is_empty());
    if let Some(path) = std::env::var_os("FAD_GEMINI_RUNTIME_PROBE") {
        assert!(
            entry
                .root_paths
                .contains(&PathBuf::from(path).display().to_string()),
            "{entry:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn sandbox_history_and_native_home_discovery_do_not_require_the_writers_environment() {
    // google-gemini/gemini-cli@1de1add13d43: config/storage.ts moves
    // sandbox-exec runtime state to homedir()/.cache/.gemini; utils/paths.ts
    // defines GEMINI_CLI_HOME as an alternate home, not the store itself.
    let dirs = TempDir::new().unwrap();
    let home = dirs.path().join("home");
    let native = dirs.path().join("other-home");
    write_runtime_session(&home, ".cache/.gemini/tmp", "sandbox");
    let regular = write_runtime_session(&native, ".gemini/tmp", "regular");
    write_runtime_session(&native, ".cache/.gemini/tmp", "seatbelt");
    let missing = dirs.path().join("absent");
    for (replacement, exact, expected, probe) in [
        (None, None, "sandbox", Some(home.join(".cache/.gemini/tmp"))),
        (
            Some(&native),
            None,
            "regular,seatbelt",
            Some(native.join(".cache/.gemini/tmp")),
        ),
        (Some(&missing), None, "", None),
        (
            Some(&native),
            Some(&regular),
            "regular",
            Some(regular.clone()),
        ),
        (Some(&native), Some(&missing), "", None),
    ] {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "gemini_runtime_store_child", "--nocapture"])
            .env("HOME", &home)
            .env("FAD_GEMINI_RUNTIME_WORK", dirs.path().join("index"))
            .env("FAD_GEMINI_RUNTIME_EXPECT", expected)
            .env_remove("SANDBOX")
            .env_remove("GEMINI_HOME")
            .env_remove("GEMINI_CLI_HOME")
            .env_remove("CASS_EXCLUDE_PATHS")
            .env_remove("FAD_GEMINI_RUNTIME_PROBE");
        if let Some(path) = replacement {
            cmd.env("GEMINI_CLI_HOME", path);
        }
        if let Some(path) = exact {
            cmd.env("GEMINI_HOME", path);
        }
        if let Some(path) = probe {
            cmd.env("FAD_GEMINI_RUNTIME_PROBE", path);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{expected:?}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn copied_homes_restore_both_runtime_stores_without_scanning_transport_siblings() {
    let tmp = TempDir::new().unwrap();
    let container = tmp.path().join("transport");
    let home = container.join("alice");
    write_runtime_session(&home, ".gemini/tmp", "regular");
    write_runtime_session(&home, ".cache/.gemini/tmp", "seatbelt");
    write_runtime_session(&container, ".cache/.gemini/tmp", "unselected");
    let origin = Origin::remote_with_host("gemini-runtime-copy", "mac");
    let mirror =
        ScanRoot::remote(container, origin, None).with_mirrored_source_path("/Users/alice");
    for root in [ScanRoot::local(home), mirror] {
        let ctx = ScanContext::with_roots(tmp.path().join("index"), vec![root], None);
        let mut ids: Vec<_> = scan_all_routes(&ctx)
            .into_iter()
            .map(|c| c.external_id.unwrap())
            .collect();
        ids.sort();
        assert_eq!(ids, ["regular", "seatbelt"]);
    }
    let probes = franken_agent_detection::default_probe_paths_tilde();
    let paths = &probes
        .into_iter()
        .find(|(slug, _)| *slug == "gemini")
        .unwrap()
        .1;
    assert!(paths.iter().any(|p| p == "~/.cache/.gemini/tmp"));
}
