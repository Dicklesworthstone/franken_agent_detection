//! Kiro's v2 and v3 stores follow `KIRO_HOME`, including v3-only profiles.
//! Isolated children exercise the feature-independent detector and, when
//! enabled, the connector without changing the test process's environment.
#![cfg(unix)]

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;
use std::time::SystemTime;

use franken_agent_detection::{
    AgentDetectOptions, AgentDetectRootOverride, detect_installed_agents,
};
use tempfile::TempDir;

const CHILD: &str = "FAD_KIRO_STORAGE_CHILD";
const EXPECTED: &str = "FAD_KIRO_STORAGE_EXPECTED";
const SCOPE: &str = "FAD_KIRO_STORAGE_SCOPE";
const V3: &str = "FAD_KIRO_STORAGE_V3";
const DATA_DIR_SCOPE: &str = "FAD_KIRO_DATA_DIR_SCOPE";
const V3_TRANSCRIPT: &str =
    "sessions/19a97a0a1eda228a/sess_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/messages.jsonl";
const LOG: &str = concat!(
    "{\"version\":\"v1\",\"kind\":\"Prompt\",\"data\":{\"content\":[{\"kind\":\"text\",\"data\":\"Saved prompt\"}],\"meta\":{\"timestamp\":1785939877}}}\n",
    "{\"version\":\"v1\",\"kind\":\"AssistantMessage\",\"data\":{\"content\":[{\"kind\":\"text\",\"data\":\"Saved reply\"}]}}\n",
);
const METADATA: &str = r#"{"session_id":"session-one","cwd":"/work/project","title":"Saved Kiro session","created_at":"2026-08-05T12:00:00Z","session_state":{"version":"v1","model_info":{"model_id":"claude-sonnet"}}}"#;
// The envelope and native session metadata follow the official integration at
// kirodotdev/KiroCrew@3a0114a4d61d6ce7312338ef704a0a9294c5e6cf:
// test_usage_kas_sessions.py and test_session_transfer_layer_b.py.
const V3_LOG: &str = concat!(
    "{\"id\":\"user-one\",\"timestamp\":\"2026-08-05T12:00:00Z\",\"payload\":{\"type\":\"user\",\"content\":\"Saved prompt\"}}\n",
    "{\"id\":\"assistant-one\",\"timestamp\":\"2026-08-05T12:00:01Z\",\"payload\":{\"type\":\"assistant\",\"operationType\":\"Say\",\"content\":\"Saved reply\"}}\n",
);
const V3_METADATA: &str = r#"{"id":"sess_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee","title":"Saved Kiro session","workspacePaths":["/work/project"],"rootPaths":["/work/project"],"modelId":"claude-sonnet"}"#;

struct Fixture {
    directory: TempDir,
    files: Vec<(PathBuf, &'static str, SystemTime)>,
    v3: bool,
}

impl Fixture {
    fn new() -> Self {
        Self::with_format(false)
    }

    fn with_format(v3: bool) -> Self {
        let directory = TempDir::new().unwrap();
        let mut files = Vec::new();
        for home in ["home/.kiro", "work profile", "selected"] {
            let transcript = directory.path().join(home).join(if v3 {
                V3_TRANSCRIPT
            } else {
                "sessions/cli/session-one.jsonl"
            });
            let store = transcript.parent().unwrap();
            std::fs::create_dir_all(store).unwrap();
            let records = if v3 {
                [("messages.jsonl", V3_LOG), ("session.json", V3_METADATA)]
            } else {
                [("session-one.jsonl", LOG), ("session-one.json", METADATA)]
            };
            for (name, bytes) in records {
                let path = store.join(name);
                std::fs::write(&path, bytes).unwrap();
                let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
                files.push((path, bytes, modified));
            }
        }
        let unrelated = directory.path().join("not-a-directory");
        std::fs::write(&unrelated, "unrelated file").unwrap();
        let modified = std::fs::metadata(&unrelated).unwrap().modified().unwrap();
        files.push((unrelated, "unrelated file", modified));
        Self {
            directory,
            files,
            v3,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.directory.path().join(relative)
    }

    fn run(&self, kiro_home: Option<&OsStr>, expected_home: Option<&str>, scope: Option<&str>) {
        self.run_with_context(kiro_home, expected_home, scope, false);
    }

    fn run_with_context(
        &self,
        kiro_home: Option<&OsStr>,
        expected_home: Option<&str>,
        scope: Option<&str>,
        data_dir_scope: bool,
    ) {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "kiro_storage_child", "--nocapture"])
            .current_dir(self.directory.path())
            .env("HOME", self.path("home"))
            .env("USERPROFILE", self.path("home"))
            .env(CHILD, self.directory.path())
            .env_remove("KIRO_HOME")
            .env_remove(EXPECTED)
            .env_remove(SCOPE)
            .env_remove(V3)
            .env_remove(DATA_DIR_SCOPE);
        if data_dir_scope {
            command.env(DATA_DIR_SCOPE, "1");
        }
        if self.v3 {
            command.env(V3, "1");
        }
        if let Some(home) = &kiro_home {
            command.env("KIRO_HOME", home);
        }
        if let Some(expected) = expected_home {
            command.env(EXPECTED, self.path(expected));
        }
        if let Some(scope) = scope {
            command.env(SCOPE, self.path(scope));
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "KIRO_HOME={kiro_home:?}, expected={expected_home:?}, scope={scope:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        for (path, bytes, modified) in &self.files {
            assert_eq!(std::fs::read(path).unwrap(), bytes.as_bytes());
            assert_eq!(
                std::fs::metadata(path).unwrap().modified().unwrap(),
                *modified
            );
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn kiro_storage_child() {
    let Some(directory) = std::env::var_os(CHILD).map(PathBuf::from) else {
        return;
    };
    let expected_home = std::env::var_os(EXPECTED).map(PathBuf::from);
    let scope = std::env::var_os(SCOPE).map(PathBuf::from);
    let v3 = std::env::var_os(V3).is_some();
    let expected_roots: Vec<PathBuf> = scope.as_ref().map_or_else(
        || {
            expected_home
                .iter()
                .flat_map(|home| [home.join("sessions/cli"), home.clone()])
                .filter(|path| path.is_dir())
                .collect()
        },
        |scope| {
            scope
                .exists()
                .then_some(scope.clone())
                .into_iter()
                .collect()
        },
    );
    let report = detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec!["kiro-cli".into()]),
        include_undetected: true,
        root_overrides: scope
            .iter()
            .map(|root| AgentDetectRootOverride {
                slug: "kiro".into(),
                root: root.clone(),
            })
            .collect(),
    })
    .unwrap();
    assert_eq!(report.installed_agents.len(), 1);
    assert_eq!(report.installed_agents[0].slug, "kiro");
    assert_eq!(
        report.installed_agents[0].detected,
        !expected_roots.is_empty()
    );
    assert_eq!(
        report.installed_agents[0].root_paths,
        expected_roots
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
    );

    #[cfg(feature = "connectors")]
    {
        use franken_agent_detection::{
            Connector, DiscoveredSourceRole, KiroConnector, ScanContext, ScanRoot, SourceScanHooks,
        };

        let ctx = scope.as_ref().map_or_else(
            || ScanContext::local_default(directory.join("cass-state"), None),
            |root| {
                if std::env::var_os(DATA_DIR_SCOPE).is_some() {
                    ScanContext::local_default(root.clone(), None)
                } else {
                    ScanContext::with_roots(
                        directory.join("cass-state"),
                        vec![ScanRoot::local(root.clone())],
                        None,
                    )
                }
            },
        );
        let connector = KiroConnector::new();
        if scope.is_none() {
            assert_eq!(connector.detect().root_paths, expected_roots);
        }
        let expected_file = expected_home.as_ref().map(|home| {
            home.join(if v3 {
                V3_TRANSCRIPT
            } else {
                "sessions/cli/session-one.jsonl"
            })
        });
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(
            discovered.len(),
            if expected_file.is_some() { 2 } else { 0 }
        );
        if let Some(file) = &expected_file {
            assert!(discovered.iter().any(|source| {
                source.source_path == *file
                    && source.role == DiscoveredSourceRole::PrimarySessionLog
            }));
            assert!(discovered.iter().any(|source| {
                source.source_path
                    == if v3 {
                        file.with_file_name("session.json")
                    } else {
                        file.with_extension("json")
                    }
                    && source.role == DiscoveredSourceRole::MetadataSidecar
            }));
        }
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), usize::from(expected_file.is_some()));
        if let Some(file) = &expected_file {
            let conversation = &conversations[0];
            assert_eq!(conversation.source_path, *file);
            assert!(!conversation.external_id.as_ref().unwrap().is_empty());
            assert_eq!(conversation.title.as_deref(), Some("Saved Kiro session"));
            assert_eq!(conversation.messages.len(), 2);
            assert_eq!(conversation.messages[0].content, "Saved prompt");
            assert_eq!(conversation.messages[1].content, "Saved reply");
        }
        let mut emitted = Vec::new();
        let mut completions = Vec::new();
        let mut complete = |completion: &franken_agent_detection::SourceCompletion| {
            completions.push(completion.source.source_path.clone());
            Ok(())
        };
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    on_source_complete: Some(&mut complete),
                    ..SourceScanHooks::default()
                },
                &mut |conversation| {
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap();
        let expected_files: Vec<_> = expected_file.into_iter().collect();
        assert_eq!(emitted, expected_files);
        assert!(completions.is_empty());
    }

    #[cfg(not(feature = "connectors"))]
    let _ = (directory, v3);
}

#[test]
fn kiro_home_relocates_detection_discovery_and_scan() {
    let fixture = Fixture::new();
    fixture.run(None, Some("home/.kiro"), None);
    fixture.run(Some(OsStr::new("")), Some("home/.kiro"), None);
    fixture.run(
        Some(fixture.path("work profile").as_os_str()),
        Some("work profile"),
        None,
    );
}

#[test]
fn kiro_missing_or_file_home_does_not_fall_back_to_another_profile() {
    let fixture = Fixture::new();
    for home in ["missing", "not-a-directory"] {
        fixture.run(Some(fixture.path(home).as_os_str()), None, None);
    }
}

#[test]
fn kiro_explicit_roots_override_the_environment_without_widening() {
    let fixture = Fixture::new();
    for scope in [
        "selected",
        "selected/sessions",
        "selected/sessions/cli",
        "selected/sessions/cli/session-one.jsonl",
    ] {
        fixture.run(
            Some(fixture.path("work profile").as_os_str()),
            Some("selected"),
            Some(scope),
        );
    }
    for scope in ["missing", "missing/sessions/cli", "missing/.kiro"] {
        fixture.run(
            Some(fixture.path("work profile").as_os_str()),
            None,
            Some(scope),
        );
    }
}

#[test]
fn v3_only_profiles_follow_default_and_configured_homes_without_legacy_cli() {
    let fixture = Fixture::with_format(true);
    assert!(!fixture.path("home/.kiro/sessions/cli").exists());
    fixture.run(None, Some("home/.kiro"), None);
    fixture.run(Some(OsStr::new("")), Some("home/.kiro"), None);
    fixture.run(
        Some(fixture.path("work profile").as_os_str()),
        Some("work profile"),
        None,
    );
    for home in ["missing", "not-a-directory"] {
        fixture.run(Some(fixture.path(home).as_os_str()), None, None);
    }
}

#[test]
fn v3_explicit_roots_and_metadata_events_stay_inside_the_selected_profile() {
    let fixture = Fixture::with_format(true);
    for scope in [
        "selected",
        "selected/sessions",
        "selected/sessions/19a97a0a1eda228a",
        "selected/sessions/19a97a0a1eda228a/sess_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        "selected/sessions/19a97a0a1eda228a/sess_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/messages.jsonl",
        "selected/sessions/19a97a0a1eda228a/sess_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/session.json",
    ] {
        fixture.run(
            Some(fixture.path("work profile").as_os_str()),
            Some("selected"),
            Some(scope),
        );
    }
    fixture.run(
        Some(fixture.path("work profile").as_os_str()),
        None,
        Some("missing/sessions"),
    );
}

#[test]
fn v3_default_mode_data_directory_never_imports_another_live_profile() {
    let mut fixture = Fixture::with_format(true);
    let live_cli = fixture.path("work profile/sessions/cli");
    std::fs::create_dir_all(&live_cli).unwrap();
    for (name, bytes) in [("session-one.jsonl", LOG), ("session-one.json", METADATA)] {
        let path = live_cli.join(name);
        std::fs::write(&path, bytes).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        fixture.files.push((path, bytes, modified));
    }
    for scope in [
        "selected",
        "selected/sessions",
        "selected/sessions/19a97a0a1eda228a/sess_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/messages.jsonl",
        "selected/sessions/19a97a0a1eda228a/sess_aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/session.json",
    ] {
        fixture.run_with_context(
            Some(fixture.path("work profile").as_os_str()),
            Some("selected"),
            Some(scope),
            true,
        );
    }
}
