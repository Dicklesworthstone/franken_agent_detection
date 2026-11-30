#![cfg(feature = "connectors")]

use std::path::PathBuf;

use franken_agent_detection::{NormalizedConversation, PathMapping, PathTrie, ScanRoot};

#[test]
fn rewrites_preserve_literal_path_roots_and_unmatched_suffixes() {
    let cases = [
        ("/work", "/local", "/work/project", "/local/project"),
        ("/work", "/local", "work/project", "work/project"),
        ("work", "local", "/work/project", "/work/project"),
        ("/", "/local", "work/project", "work/project"),
        (
            "/work",
            "/local",
            "/workspace/project",
            "/workspace/project",
        ),
        ("/work", "/local", "/work//project/", "/local//project/"),
        ("/work/", "/local", "/work", "/work"),
        ("/work/", "/local", "/work/project/", "/local/project/"),
        (
            r"C:\work",
            r"D:\local",
            r"C:work\project",
            r"C:work\project",
        ),
        (
            r"C:\work",
            r"D:\local",
            "C:/work/project",
            "C:/work/project",
        ),
        (
            r"C:\work",
            "/local",
            r"C:\work\project/file",
            r"/local\project/file",
        ),
        (
            r"\\server\share",
            r"D:\local",
            r"server\share\project",
            r"server\share\project",
        ),
        ("/工作", "/local", "/工作/项目/", "/local/项目/"),
    ];
    for (from, to, path, expected) in cases {
        let mapping = PathMapping::new(from, to);
        let trie = PathTrie::from_mappings(std::slice::from_ref(&mapping));
        let root = ScanRoot::local(PathBuf::from("/histories")).with_mapping(mapping.clone());
        assert_eq!(
            mapping.apply(path).unwrap_or_else(|| path.to_string()),
            expected
        );
        assert_eq!(
            trie.lookup(path, None),
            expected,
            "trie: {from:?}, {path:?}"
        );
        assert_eq!(
            root.rewrite_workspace(path, None),
            expected,
            "scan root: {from:?}, {path:?}"
        );
    }
}

#[test]
fn equal_prefixes_use_first_applicable_rule_and_longer_prefixes_win() {
    let scoped = PathMapping::with_agents("/work", "/claude", vec!["claude".to_string()]);
    let general = PathMapping::new("/work", "/general");
    for (mappings, agent, expected) in [
        (
            vec![scoped.clone(), general.clone()],
            Some("claude_code"),
            "/claude/project",
        ),
        (
            vec![general.clone(), scoped.clone()],
            Some("claude-code"),
            "/general/project",
        ),
        (
            vec![scoped.clone(), general.clone()],
            Some("codex"),
            "/general/project",
        ),
        (vec![scoped, general], None, "/general/project"),
    ] {
        let mut root = ScanRoot::local(PathBuf::from("/histories"));
        root.workspace_rewrites = mappings.clone();
        let trie = PathTrie::from_mappings(&mappings);
        assert_eq!(
            root.rewrite_workspace_linear("/work/project", agent),
            expected
        );
        assert_eq!(root.rewrite_workspace("/work/project", agent), expected);
        assert_eq!(trie.lookup("/work/project", agent), expected);
    }

    // Trailing separators are significant parts of the literal prefix.
    let root = ScanRoot::local(PathBuf::from("/histories"))
        .with_rewrite("/work/", "/specific")
        .with_rewrite("/work", "/broad");
    assert_eq!(
        root.rewrite_workspace("/work/project", None),
        "/specific/project"
    );
    assert_eq!(root.rewrite_workspace("/work", None), "/broad");
}

#[test]
fn public_mapping_edits_take_effect_after_the_cache_is_warm() {
    let mut root = ScanRoot::local(PathBuf::from("/histories")).with_rewrite("/work", "/first");
    assert_eq!(
        root.rewrite_workspace("/work/project", None),
        "/first/project"
    );

    root.workspace_rewrites[0].to = "/edited".to_string();
    assert_eq!(
        root.rewrite_workspace("/work/project", None),
        "/edited/project"
    );

    root.workspace_rewrites[0].agents = Some(vec!["claude".to_string()]);
    assert_eq!(
        root.rewrite_workspace("/work/project", None),
        "/work/project"
    );
    assert_eq!(
        root.rewrite_workspace("/work/project", Some("claude-code")),
        "/edited/project"
    );

    root.workspace_rewrites
        .insert(0, PathMapping::new("/work", "/new-first"));
    assert_eq!(
        root.rewrite_workspace("/work/project", Some("claude_code")),
        "/new-first/project"
    );
    root.workspace_rewrites.swap(0, 1);
    assert_eq!(
        root.rewrite_workspace("/work/project", Some("claude_code")),
        "/edited/project"
    );
    root.workspace_rewrites.remove(0);
    assert_eq!(
        root.rewrite_workspace("/work/project", None),
        "/new-first/project"
    );
    root.workspace_rewrites.clear();
    assert_eq!(
        root.rewrite_workspace("/work/project", None),
        "/work/project"
    );
}

#[test]
fn conversation_rewrites_preserve_original_attribution_after_mapping_changes() {
    let mut root = ScanRoot::local(PathBuf::from("/histories"))
        .with_agent_rewrite("/work", "/old", vec!["openclaw".to_string()])
        .with_rewrite("/work", "/fallback");
    let _ = root.rewrite_workspace("/work/project", Some("openclaw/main"));
    root.workspace_rewrites[0].to = "/current".to_string();
    let mut conversation = NormalizedConversation {
        agent_slug: "openclaw/main".to_string(),
        external_id: Some("session".to_string()),
        title: None,
        workspace: Some(PathBuf::from("/work/project")),
        source_path: PathBuf::from("/histories/session.jsonl"),
        started_at: None,
        ended_at: None,
        metadata: serde_json::json!({}),
        messages: Vec::new(),
    };
    root.apply_workspace_rewrite(&mut conversation);
    assert_eq!(
        conversation.workspace,
        Some(PathBuf::from("/current/project"))
    );
    assert_eq!(
        conversation.metadata["cass"]["workspace_original"],
        "/work/project"
    );
}
