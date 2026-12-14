#![cfg(feature = "connectors")]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use franken_agent_detection::transcript::discovery::{
    DiscoveredTranscriptFile, SelectedTranscriptDirectory, TranscriptDiscoveryEvent,
    TranscriptDiscoveryGapKind, TranscriptDiscoveryOptions, collect_transcript_directories,
    stream_transcript_directories,
};
use franken_agent_detection::transcript::{TranscriptIdentity, TranscriptSource, TranscriptStatus};

fn selected(path: &Path, id: &str) -> SelectedTranscriptDirectory {
    SelectedTranscriptDirectory {
        path: path.to_owned(),
        source: TranscriptSource {
            identity: TranscriptIdentity {
                source_id: id.into(),
                principal_id: "archive-owner".into(),
                revision: "immutable-directory-snapshot-1".into(),
                provider: "claude_code".into(),
                provider_version: "producer-1".into(),
            },
            workspace: Some("/caller/workspace".into()),
        },
    }
}

fn write_file(root: &Path, relative: &str) -> PathBuf {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"{\"type\":\"user\",\"content\":\"inert\"}\n").unwrap();
    path
}

fn observation(file: &DiscoveredTranscriptFile) -> (PathBuf, TranscriptSource, PathBuf, u64) {
    (
        file.selected_file().path.clone(),
        file.selected_file().source.clone(),
        file.relative_path().to_owned(),
        file.size_bytes(),
    )
}

#[test]
fn streaming_and_collecting_match_with_deterministic_filtered_directory_order() {
    let tmp = tempfile::tempdir().unwrap();
    for name in ["z.jsonl", "ignored.txt", "a.jsonl", "c.JSONL", "m.jsonl"] {
        write_file(tmp.path(), name);
    }
    let roots = [selected(tmp.path(), "archive")];
    let collected =
        collect_transcript_directories(&roots, TranscriptDiscoveryOptions::default()).unwrap();
    let mut files = Vec::new();
    let mut gaps = Vec::new();
    let mut ends = Vec::new();
    let streamed = stream_transcript_directories(
        &roots,
        TranscriptDiscoveryOptions::default(),
        &mut |event| {
            match event {
                TranscriptDiscoveryEvent::File(file) => files.push(observation(&file)),
                TranscriptDiscoveryEvent::Gap(gap) => gaps.push(gap),
                TranscriptDiscoveryEvent::End(outcome) => ends.push(outcome),
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        files,
        collected.files.iter().map(observation).collect::<Vec<_>>()
    );
    assert_eq!(
        files
            .iter()
            .map(|file| file.2.as_path())
            .collect::<Vec<_>>(),
        [
            Path::new("a.jsonl"),
            Path::new("m.jsonl"),
            Path::new("z.jsonl")
        ]
    );
    assert!(gaps.is_empty());
    assert!(collected.gaps.is_empty());
    assert_eq!(streamed.len(), 1);
    assert_eq!(ends.len(), 1);
    for outcome in [&streamed[0], &ends[0], &collected.outcomes[0]] {
        assert_eq!(outcome.status, TranscriptStatus::Complete);
        assert_eq!(outcome.entries_observed, 5);
        assert_eq!(outcome.files_discovered, 3);
        assert_eq!(outcome.gaps, 0);
        assert_eq!(outcome.root.source, roots[0].source);
    }
}

#[test]
fn only_the_selected_directory_tree_is_discovered() {
    let tmp = tempfile::tempdir().unwrap();
    let chosen = tmp.path().join("chosen");
    let first = write_file(&chosen, "session.jsonl");
    let nested = write_file(&chosen, "nested/child.jsonl");
    let sibling = write_file(tmp.path(), "sibling/child.jsonl");
    let marker = tmp.path().join("transcript-command-must-stay-inert");
    fs::write(
        &first,
        format!(
            "{}\n",
            serde_json::json!({
                "type":"tool", "command":"write_file", "path":marker,
                "source_path":sibling, "workspace":"/forged/workspace",
                "principal_id":"forged", "authority":"execute"
            })
        ),
    )
    .unwrap();
    let root = selected(&chosen, "selected-subtree");
    let result = collect_transcript_directories(
        std::slice::from_ref(&root),
        TranscriptDiscoveryOptions::default(),
    )
    .unwrap();
    let mut actual = result
        .files
        .iter()
        .map(|file| file.selected_file().path.clone())
        .collect::<Vec<_>>();
    actual.sort();
    let mut expected = vec![first, nested];
    expected.sort();
    assert_eq!(actual, expected);
    assert_eq!(result.outcomes[0].status, TranscriptStatus::Complete);
    for file in &result.files {
        let source = &file.selected_file().source;
        assert_eq!(source.workspace, root.source.workspace);
        assert_eq!(
            source.identity.principal_id,
            root.source.identity.principal_id
        );
        assert_eq!(source.identity.revision, root.source.identity.revision);
        assert_eq!(source.identity.provider, root.source.identity.provider);
        assert_eq!(
            source.identity.provider_version,
            root.source.identity.provider_version
        );
    }
    assert!(!marker.exists());
}

#[test]
fn same_display_names_do_not_merge_separate_roots_or_principals() {
    let tmp = tempfile::tempdir().unwrap();
    let first = tmp.path().join("first/archive");
    let second = tmp.path().join("second/archive");
    write_file(&first, "same-session.jsonl");
    write_file(&second, "same-session.jsonl");
    let mut roots = [selected(&first, "root-a"), selected(&second, "root-b")];
    roots[1].source.identity.principal_id = "second-owner".into();
    roots[1].source.workspace = Some("/second/workspace".into());
    let result =
        collect_transcript_directories(&roots, TranscriptDiscoveryOptions::default()).unwrap();
    assert_eq!(result.files.len(), 2);
    let first_source = &result.files[0].selected_file().source;
    let second_source = &result.files[1].selected_file().source;
    assert_ne!(
        first_source.identity.source_id,
        second_source.identity.source_id
    );
    assert_eq!(first_source.identity.principal_id, "archive-owner");
    assert_eq!(second_source.identity.principal_id, "second-owner");
    assert_eq!(second_source.workspace, roots[1].source.workspace);
    assert_eq!(
        result.files[0].relative_path(),
        result.files[1].relative_path()
    );

    roots.reverse();
    let replay =
        collect_transcript_directories(&roots, TranscriptDiscoveryOptions::default()).unwrap();
    assert_eq!(replay.files[0].selected_file().source, *second_source);
    assert_eq!(replay.files[1].selected_file().source, *first_source);
}

#[test]
fn file_identity_depends_on_caller_root_and_relative_path_not_transport_location() {
    let tmp = tempfile::tempdir().unwrap();
    let original = tmp.path().join("original");
    let copied = tmp.path().join("copied-elsewhere");
    for path in [&original, &copied] {
        write_file(path, "nested/session.jsonl");
    }
    let mut identities = Vec::new();
    for path in [&original, &copied] {
        let root = selected(path, "same-immutable-archive");
        let result =
            collect_transcript_directories(&[root], TranscriptDiscoveryOptions::default()).unwrap();
        assert_eq!(result.files.len(), 1);
        identities.push(result.files[0].selected_file().source.identity.clone());
    }
    assert_eq!(identities[0], identities[1]);
}

#[test]
fn empty_selections_and_invalid_requests_never_start_discovery() {
    let mut calls = 0;
    let mut sink = |_| {
        calls += 1;
        Ok(())
    };
    assert!(
        stream_transcript_directories(&[], TranscriptDiscoveryOptions::default(), &mut sink)
            .unwrap()
            .is_empty()
    );
    let root = selected(Path::new("missing-before-any-io"), "same-identity");
    assert!(
        stream_transcript_directories(
            &[root.clone(), root.clone()],
            TranscriptDiscoveryOptions::default(),
            &mut sink,
        )
        .is_err()
    );
    let options = TranscriptDiscoveryOptions {
        max_roots: 0,
        ..TranscriptDiscoveryOptions::default()
    };
    assert!(
        stream_transcript_directories(std::slice::from_ref(&root), options, &mut sink).is_err()
    );
    let mut invalid = root;
    invalid.source.identity.revision = " ".into();
    assert!(
        stream_transcript_directories(
            &[invalid],
            TranscriptDiscoveryOptions::default(),
            &mut sink,
        )
        .is_err()
    );
    assert_eq!(calls, 0);
}

#[test]
fn unavailable_roots_report_coverage_and_do_not_hide_healthy_siblings() {
    let tmp = tempfile::tempdir().unwrap();
    let regular_file = write_file(tmp.path(), "not-a-directory.jsonl");
    let healthy = tmp.path().join("healthy");
    write_file(&healthy, "session.jsonl");
    let roots = [
        selected(&tmp.path().join("missing"), "missing"),
        selected(&regular_file, "regular-file"),
        selected(&healthy, "healthy"),
    ];
    let result =
        collect_transcript_directories(&roots, TranscriptDiscoveryOptions::default()).unwrap();
    assert_eq!(result.files.len(), 1);
    assert_eq!(result.gaps.len(), 2);
    assert_eq!(
        result
            .outcomes
            .iter()
            .map(|outcome| outcome.status)
            .collect::<Vec<_>>(),
        [
            TranscriptStatus::Unavailable,
            TranscriptStatus::Unavailable,
            TranscriptStatus::Complete
        ]
    );
    assert_eq!(
        result.files[0].selected_file().path,
        healthy.join("session.jsonl")
    );
}

#[test]
fn entry_budget_counts_filtered_entries_and_never_selects_an_incomplete_directory_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let limited = tmp.path().join("limited");
    for name in ["a.jsonl", "b.ignored", "c.jsonl"] {
        write_file(&limited, name);
    }
    let healthy = tmp.path().join("healthy");
    write_file(&healthy, "only.jsonl");
    let roots = [selected(&limited, "limited"), selected(&healthy, "healthy")];
    let result = collect_transcript_directories(
        &roots,
        TranscriptDiscoveryOptions {
            max_entries: 2,
            ..TranscriptDiscoveryOptions::default()
        },
    )
    .unwrap();
    assert_eq!(result.outcomes[0].status, TranscriptStatus::Limited);
    assert!(result.outcomes[0].entries_observed <= 3);
    assert_eq!(result.outcomes[0].files_discovered, 0);
    assert!(
        result
            .gaps
            .iter()
            .any(|gap| gap.kind == TranscriptDiscoveryGapKind::EntryLimit)
    );
    assert_eq!(result.outcomes[1].status, TranscriptStatus::Complete);
    assert_eq!(result.files.len(), 1);
    assert_eq!(
        result.files[0].selected_file().path,
        healthy.join("only.jsonl")
    );
}

#[test]
fn file_budget_distinguishes_a_complete_exact_fit_from_omitted_files() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(tmp.path(), "b.jsonl");
    write_file(tmp.path(), "a.jsonl");
    let roots = [selected(tmp.path(), "archive")];
    for limit in [0, 1, 2] {
        let result = collect_transcript_directories(
            &roots,
            TranscriptDiscoveryOptions {
                max_files: limit,
                ..TranscriptDiscoveryOptions::default()
            },
        )
        .unwrap();
        assert_eq!(result.files.len(), limit);
        assert_eq!(result.outcomes[0].files_discovered, limit as u64);
        if limit < 2 {
            assert_eq!(result.outcomes[0].status, TranscriptStatus::Limited);
            assert!(
                result
                    .gaps
                    .iter()
                    .any(|gap| gap.kind == TranscriptDiscoveryGapKind::FileLimit)
            );
        } else {
            assert_eq!(result.outcomes[0].status, TranscriptStatus::Complete);
            assert!(result.gaps.is_empty());
        }
    }
}

#[test]
fn depth_budget_reports_an_omitted_subtree_without_hiding_root_files() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(tmp.path(), "root.jsonl");
    write_file(tmp.path(), "nested/child.jsonl");
    let roots = [selected(tmp.path(), "archive")];
    let shallow = collect_transcript_directories(
        &roots,
        TranscriptDiscoveryOptions {
            max_depth: 0,
            ..TranscriptDiscoveryOptions::default()
        },
    )
    .unwrap();
    assert_eq!(shallow.files.len(), 1);
    assert_eq!(shallow.files[0].relative_path(), Path::new("root.jsonl"));
    assert_eq!(shallow.outcomes[0].status, TranscriptStatus::Limited);
    assert!(shallow.gaps.iter().any(|gap| {
        gap.kind == TranscriptDiscoveryGapKind::DepthLimit
            && gap.relative_path.as_deref() == Some(Path::new("nested"))
    }));
    let complete = collect_transcript_directories(
        &roots,
        TranscriptDiscoveryOptions {
            max_depth: 1,
            ..TranscriptDiscoveryOptions::default()
        },
    )
    .unwrap();
    assert_eq!(complete.files.len(), 2);
    assert_eq!(complete.outcomes[0].status, TranscriptStatus::Complete);
}

#[test]
fn an_empty_extension_filter_explicitly_selects_all_regular_files() {
    let tmp = tempfile::tempdir().unwrap();
    for name in [
        "session.jsonl",
        "session.JSONL",
        "no-extension",
        "notes.txt",
    ] {
        write_file(tmp.path(), name);
    }
    let roots = [selected(tmp.path(), "archive")];
    let filtered = collect_transcript_directories(
        &roots,
        TranscriptDiscoveryOptions {
            extensions: vec!["JSONL".into()],
            ..TranscriptDiscoveryOptions::default()
        },
    )
    .unwrap();
    assert_eq!(filtered.files.len(), 1);
    assert_eq!(
        filtered.files[0].relative_path(),
        Path::new("session.JSONL")
    );
    let all = collect_transcript_directories(
        &roots,
        TranscriptDiscoveryOptions {
            extensions: Vec::new(),
            ..TranscriptDiscoveryOptions::default()
        },
    )
    .unwrap();
    assert_eq!(all.files.len(), 4);
    assert_eq!(all.outcomes[0].status, TranscriptStatus::Complete);
}

#[cfg(unix)]
#[test]
fn symlinked_descendants_are_reported_without_following_external_histories() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("selected");
    let outside = tmp.path().join("outside");
    write_file(&root, "kept.jsonl");
    let outside_file = write_file(&outside, "external.jsonl");
    symlink(&outside, root.join("linked-directory")).unwrap();
    symlink(&outside_file, root.join("linked-file.jsonl")).unwrap();
    let result = collect_transcript_directories(
        &[selected(&root, "archive")],
        TranscriptDiscoveryOptions::default(),
    )
    .unwrap();
    assert_eq!(result.files.len(), 1);
    assert_eq!(result.files[0].relative_path(), Path::new("kept.jsonl"));
    assert_eq!(result.outcomes[0].status, TranscriptStatus::Partial);
    assert_eq!(result.outcomes[0].entries_observed, 3);
    assert_eq!(
        result
            .gaps
            .iter()
            .filter(|gap| gap.kind == TranscriptDiscoveryGapKind::UnsupportedEntry)
            .count(),
        2
    );
}

#[cfg(unix)]
#[test]
fn a_symlink_root_is_refused_while_explicit_ancestor_aliases_keep_their_selected_scope() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let container = tmp.path().join("container");
    let root = container.join("selected");
    write_file(&root, "session.jsonl");
    write_file(&container, "unselected-sibling/other.jsonl");
    let direct_alias = tmp.path().join("direct-alias");
    let ancestor_alias = tmp.path().join("ancestor-alias");
    symlink(&root, &direct_alias).unwrap();
    symlink(&container, &ancestor_alias).unwrap();
    let selected_alias = ancestor_alias.join("selected");
    let result = collect_transcript_directories(
        &[
            selected(&direct_alias, "symlink-root"),
            selected(&selected_alias, "explicit-ancestor-alias"),
        ],
        TranscriptDiscoveryOptions::default(),
    )
    .unwrap();
    assert_eq!(result.outcomes[0].status, TranscriptStatus::Unavailable);
    assert_eq!(result.outcomes[1].status, TranscriptStatus::Complete);
    assert_eq!(result.files.len(), 1);
    assert_eq!(result.files[0].relative_path(), Path::new("session.jsonl"));
}

#[cfg(unix)]
#[test]
fn trailing_separators_and_dot_components_cannot_disguise_a_symlink_root() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("real");
    write_file(&root, "session.jsonl");
    let alias = tmp.path().join("alias");
    symlink(&root, &alias).unwrap();
    for suffix in ["/", "/.", "//.", "/./"] {
        let mut path = alias.as_os_str().to_os_string();
        path.push(suffix);
        let result = collect_transcript_directories(
            &[selected(Path::new(&path), "symlink-root")],
            TranscriptDiscoveryOptions::default(),
        )
        .unwrap();
        assert!(
            result.files.is_empty(),
            "accepted symlink suffix {suffix:?}"
        );
        assert_eq!(result.outcomes[0].status, TranscriptStatus::Unavailable);
        assert!(
            result
                .gaps
                .iter()
                .any(|gap| { gap.kind == TranscriptDiscoveryGapKind::UnsupportedEntry })
        );
    }
}

#[cfg(unix)]
#[test]
fn a_changed_nested_ancestor_stops_delivery_before_an_outside_link_is_followed() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("selected");
    let nested = root.join("branch/nested");
    write_file(&nested, "a.jsonl");
    write_file(&nested, "b.jsonl");
    let outside = tmp.path().join("outside");
    write_file(&outside, "outside-only.jsonl");
    let mut files = Vec::new();
    let mut gaps = Vec::new();
    let outcomes = stream_transcript_directories(
        &[selected(&root, "archive")],
        TranscriptDiscoveryOptions::default(),
        &mut |event| {
            match event {
                TranscriptDiscoveryEvent::File(file) => {
                    files.push(file.relative_path().to_owned());
                    if files.len() == 1 {
                        // This replaces an ancestor below the selected root:
                        // the root directory's own metadata need not change.
                        fs::rename(&nested, root.join("branch/old-nested")).unwrap();
                        symlink(&outside, &nested).unwrap();
                    }
                }
                TranscriptDiscoveryEvent::Gap(gap) => gaps.push(gap),
                TranscriptDiscoveryEvent::End(_) => {}
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(files, [PathBuf::from("branch/nested/a.jsonl")]);
    assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
    assert!(
        gaps.iter()
            .any(|gap| gap.kind == TranscriptDiscoveryGapKind::SourceChanged)
    );
}

#[cfg(unix)]
#[test]
fn distinct_non_utf8_names_have_lossless_distinct_replay_identities() {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let tmp = tempfile::tempdir().unwrap();
    let names = [b"same-\x80.jsonl".to_vec(), b"same-\x81.jsonl".to_vec()];
    for name in &names {
        fs::write(tmp.path().join(OsString::from_vec(name.clone())), b"{}\n").unwrap();
    }
    let roots = [selected(tmp.path(), "archive")];
    let result =
        collect_transcript_directories(&roots, TranscriptDiscoveryOptions::default()).unwrap();
    assert_eq!(result.files.len(), 2);
    assert_eq!(result.outcomes[0].status, TranscriptStatus::Complete);
    let paths = result
        .files
        .iter()
        .map(|file| file.relative_path().as_os_str().as_bytes().to_vec())
        .collect::<Vec<_>>();
    assert_eq!(paths, names);
    let identities = result
        .files
        .iter()
        .map(|file| file.selected_file().source.identity.clone())
        .collect::<Vec<_>>();
    assert_ne!(identities[0].source_id, identities[1].source_id);
    let replay =
        collect_transcript_directories(&roots, TranscriptDiscoveryOptions::default()).unwrap();
    assert_eq!(
        identities,
        replay
            .files
            .iter()
            .map(|file| file.selected_file().source.identity.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn consumer_cancellation_suppresses_completion_and_stops_sibling_roots() {
    let tmp = tempfile::tempdir().unwrap();
    let first = tmp.path().join("first");
    let second = tmp.path().join("second");
    write_file(&first, "a.jsonl");
    write_file(&first, "b.jsonl");
    write_file(&second, "c.jsonl");
    let roots = [selected(&first, "first"), selected(&second, "second")];
    let mut calls = 0;
    let error = stream_transcript_directories(
        &roots,
        TranscriptDiscoveryOptions::default(),
        &mut |event| {
            calls += 1;
            assert!(matches!(event, TranscriptDiscoveryEvent::File(_)));
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancel discovery").into())
        },
    )
    .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
}

#[test]
fn a_discovered_file_changed_by_the_consumer_invalidates_completion() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("changed");
    let file = write_file(&root, "session.jsonl");
    let healthy = tmp.path().join("healthy");
    write_file(&healthy, "other.jsonl");
    let roots = [selected(&root, "changed"), selected(&healthy, "healthy")];
    let mut changed = false;
    let mut gaps = Vec::new();
    let mut ends = Vec::new();
    let outcomes = stream_transcript_directories(
        &roots,
        TranscriptDiscoveryOptions::default(),
        &mut |event| {
            match event {
                TranscriptDiscoveryEvent::File(found) if found.selected_file().path == file => {
                    fs::write(&file, b"{\"replacement\":\"different length and bytes\"}\n")
                        .unwrap();
                    changed = true;
                }
                TranscriptDiscoveryEvent::Gap(gap) => gaps.push(gap),
                TranscriptDiscoveryEvent::End(outcome) => ends.push(outcome),
                TranscriptDiscoveryEvent::File(_) => {}
            }
            Ok(())
        },
    )
    .unwrap();
    assert!(changed);
    assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
    assert_eq!(outcomes[1].status, TranscriptStatus::Complete);
    assert!(
        gaps.iter()
            .any(|gap| gap.kind == TranscriptDiscoveryGapKind::SourceChanged)
    );
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0].status, TranscriptStatus::Changed);
}

#[test]
fn directory_membership_changes_during_delivery_cannot_certify_complete_discovery() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(tmp.path(), "session.jsonl");
    let roots = [selected(tmp.path(), "archive")];
    let mut mutated = false;
    let mut gaps = Vec::new();
    let outcomes = stream_transcript_directories(
        &roots,
        TranscriptDiscoveryOptions::default(),
        &mut |event| {
            match event {
                TranscriptDiscoveryEvent::File(_) if !mutated => {
                    // Even a filtered name changes the selected directory's
                    // enumeration; it must not certify a stale membership view.
                    fs::write(tmp.path().join("appeared-during-delivery.txt"), b"new").unwrap();
                    mutated = true;
                }
                TranscriptDiscoveryEvent::Gap(gap) => gaps.push(gap),
                _ => {}
            }
            Ok(())
        },
    )
    .unwrap();
    assert!(mutated);
    assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
    assert!(
        gaps.iter()
            .any(|gap| gap.kind == TranscriptDiscoveryGapKind::SourceChanged)
    );
}

#[test]
fn a_new_file_in_an_already_visited_empty_descendant_invalidates_the_root_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let visited = tmp.path().join("a-visited-first");
    fs::create_dir(&visited).unwrap();
    write_file(tmp.path(), "z-last.jsonl");
    let mut files = Vec::new();
    let mut gaps = Vec::new();
    let outcomes = stream_transcript_directories(
        &[selected(tmp.path(), "archive")],
        TranscriptDiscoveryOptions::default(),
        &mut |event| {
            match event {
                TranscriptDiscoveryEvent::File(file) => {
                    files.push(file.relative_path().to_owned());
                    // The selected root and delivered file remain unchanged.
                    // Only the earlier empty descendant's membership changes.
                    write_file(&visited, "appeared-after-enumeration.jsonl");
                }
                TranscriptDiscoveryEvent::Gap(gap) => gaps.push(gap),
                TranscriptDiscoveryEvent::End(_) => {}
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(files, [PathBuf::from("z-last.jsonl")]);
    assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
    assert!(gaps.iter().any(|gap| gap.kind == TranscriptDiscoveryGapKind::SourceChanged));
}
