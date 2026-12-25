#![cfg(feature = "connectors")]

use franken_agent_detection::{
    Connector, Origin, ScanContext, ScanRoot, SourceCompletion, SourceScanHooks, WindsurfConnector,
    extract_tokens_for_agent,
};
use std::fs;
use std::path::Path;

const HEADER: &str = "# Cascade Chat Conversation\n\n  Note: _This is purely the output of the chat conversation and does not contain any raw data, codebase snippets, etc. used to generate the output._\n\n";
const SAMPLE: &str = "### Planner Response\n\nOpening the project.\n\n### User Input\n\nRepair pagination.\n\n*User accepted the command `git commit -m \"Fix\n\npaging\"`*\n\n*Viewed [main.rs](file:///example/main.rs)*\n\n### Planner Response\n\nFirst paragraph.\n\n~~~~markdown\n### User Input\n\n*Edited relevant file*\n~~~\n\n### Planner Response\n~~~~\n\n*ordinary italic prose*\n\nFixed it.";

fn ctx(base: &Path, roots: Vec<ScanRoot>) -> ScanContext {
    ScanContext::with_roots(base.to_path_buf(), roots, None)
}

fn write(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        format!("\u{feff}{HEADER}{SAMPLE}").replace('\n', "\r\n"),
    )
    .unwrap();
}

#[test]
fn exact_export_recovers_planner_first_dialogue_and_action_summaries() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("Fix paging.MD");
    write(&file);
    let connector = WindsurfConnector::new();
    let context = ctx(tmp.path(), vec![ScanRoot::local(file.clone())]);
    let sources = connector.discover_source_files(&context).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, file);
    let mut receipts = Vec::new();
    let mut complete = |source: &SourceCompletion| {
        receipts.push(source.source.source_path.clone());
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        should_scan_source: None,
        on_source_complete: Some(&mut complete),
    };
    let mut output = Vec::new();
    connector
        .scan_with_source_boundaries(&context, &mut hooks, &mut |conv| {
            output.push(conv);
            Ok(())
        })
        .unwrap();
    assert_eq!(receipts, [file.clone()]);
    let conversation = &output[0];
    assert_eq!(conversation.title.as_deref(), Some("Repair pagination."));
    assert_eq!(conversation.metadata["source"], "cascade_markdown_export");
    assert_eq!(conversation.started_at, None);
    let messages = &conversation.messages;
    assert_eq!(
        messages.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
        ["assistant", "user", "tool", "tool", "assistant"]
    );
    assert!(messages[2].content.contains("Fix\n\npaging"));
    assert!(messages[3].content.contains("main.rs"));
    assert!(
        messages[4]
            .content
            .contains("### User Input\n\n*Edited relevant file*")
    );
    assert!(
        messages[4]
            .content
            .contains("~~~\n\n### Planner Response\n~~~~")
    );
    assert!(messages[4].content.contains("*ordinary italic prose*"));
    assert!(messages.iter().all(|m| m.invocations.is_empty()
        && extract_tokens_for_agent("windsurf", &m.extra, &m.content, &m.role).tool_call_count
            == 0));

    let base_only = ctx(&file, vec![]);
    assert_eq!(
        connector.scan(&base_only).unwrap()[0].external_id,
        conversation.external_id
    );
}

#[test]
fn foreign_markdown_and_directory_selections_do_not_discover_exports() {
    let tmp = tempfile::tempdir().unwrap();
    let connector = WindsurfConnector::new();
    write(&tmp.path().join("downloads/real.md"));
    write(&tmp.path().join(".windsurf/transcripts/real.md"));
    let impostors = [
        ("project.md", "### User Input\n\nhello".to_owned()),
        (
            "ambiguous.md",
            "# Cascade Chat Conversation\n\n### User Input\n\nhello".to_owned(),
        ),
        (
            "example.md",
            format!("{HEADER}```md\n### User Input\n\nhello\n```"),
        ),
    ];
    for (name, content) in impostors {
        let file = tmp.path().join(name);
        fs::write(&file, content).unwrap();
        let context = ctx(tmp.path(), vec![ScanRoot::local(file)]);
        assert!(
            connector
                .discover_source_files(&context)
                .unwrap()
                .is_empty()
        );
        assert!(connector.scan(&context).unwrap().is_empty());
    }
    for directory in [
        tmp.path().to_owned(),
        tmp.path().join("downloads"),
        tmp.path().join(".windsurf/transcripts"),
    ] {
        let context = ctx(tmp.path(), vec![ScanRoot::local(directory)]);
        assert!(
            connector
                .discover_source_files(&context)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn same_title_exports_have_separate_ids_and_remote_ids_survive_transport_relocation() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a/history.md");
    let b = tmp.path().join("b/history.md");
    write(&a);
    write(&b);
    let connector = WindsurfConnector::new();
    let context = ctx(
        tmp.path(),
        vec![ScanRoot::local(a.clone()), ScanRoot::local(b.clone())],
    );
    let convs = connector.scan(&context).unwrap();
    assert_eq!(convs.len(), 2);
    assert_ne!(convs[0].external_id, convs[1].external_id);
    let remote = |file: &Path, selected: &str| {
        ScanRoot::remote(
            file.parent().unwrap().to_owned(),
            Origin::remote("workstation"),
            None,
        )
        .with_mirrored_source_path(selected)
    };
    let selected = "/home/dev/Downloads/history.md";
    let first = connector
        .scan(&ctx(tmp.path(), vec![remote(&a, selected)]))
        .unwrap();
    let relocated = connector
        .scan(&ctx(tmp.path(), vec![remote(&b, selected)]))
        .unwrap();
    assert_eq!(first[0].external_id, relocated[0].external_id);
    assert_eq!(first[0].metadata["origin"]["source_id"], "workstation");
    let duplicate = ctx(tmp.path(), vec![remote(&a, selected), remote(&b, selected)]);
    assert_eq!(
        connector.discover_source_files(&duplicate).unwrap().len(),
        1
    );
    assert_eq!(connector.scan(&duplicate).unwrap().len(), 1);
    let missing = ctx(
        tmp.path(),
        vec![remote(&a, "/home/dev/Downloads/missing.md")],
    );
    assert!(
        connector
            .discover_source_files(&missing)
            .unwrap()
            .is_empty()
    );
}
