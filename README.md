# franken-agent-detection

<div align="center">
  <img src="fad_illustration.webp" alt="franken-agent-detection - local deterministic coding-agent installation detection">
</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/franken-agent-detection.svg)](https://crates.io/crates/franken-agent-detection)
[![docs.rs](https://img.shields.io/docsrs/franken-agent-detection)](https://docs.rs/franken-agent-detection)
[![License: MIT](https://img.shields.io/badge/license-MIT-green.svg)](LICENSE)

</div>

A Rust crate with two layers for working with local coding-agent tools:

1. **Detection** (always available, no features): which coding agents are
   installed on this machine, as one stable, JSON-serializable report.
2. **Connectors** (`connectors` feature and friends): read each agent's own
   session history into one normalized conversation model, with discovery,
   provenance, streaming and resumable ingestion. This is the parsing layer
   [`cass`](https://github.com/Dicklesworthstone/coding_agent_session_search)
   builds its search index on.

```bash
cargo add franken-agent-detection                                # detection only
cargo add franken-agent-detection --features all-connectors      # every connector
```

Everything is synchronous, local and read-only: no async runtime, no network,
and no connector ever writes to an agent's store.

## Detection

```rust
use franken_agent_detection::{
    detect_installed_agents, AgentDetectOptions, AgentDetectRootOverride,
};
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let report = detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec!["codex".into(), "gemini".into()]),
        include_undetected: true,
        root_overrides: vec![AgentDetectRootOverride {
            slug: "codex".into(),
            root: PathBuf::from("/tmp/mock-codex"),
        }],
    })?;

    println!(
        "Detected {} of {}",
        report.summary.detected_count, report.summary.total_count
    );
    Ok(())
}
```

| Item | Purpose |
|---|---|
| `detect_installed_agents` | Run filesystem probes and produce the full report |
| `AgentDetectOptions` | Connector filtering (`only_connectors`), `include_undetected`, `root_overrides` |
| `InstalledAgentDetectionReport` | `format_version`, `installed_agents` (slug, evidence, root paths), `summary` |
| `default_probe_paths_tilde` | The `~/…` probe table, e.g. for remote probing over SSH |
| `AgentDetectError` | `UnknownConnectors` (slug not recognized) |

Slugs are normalized (`claude-code` → `claude`, `oh-my-pi` → `omp`, …);
unknown slugs are an explicit error. Probe roots honor the agents' own
environment overrides (`CODEX_HOME`, `PI_CODING_AGENT_DIR`, `CLAUDE_CONFIG_DIR`,
…) and `root_overrides` makes tests deterministic.

`PI_SESSIONS_DIR` adds a sessions location alongside `~/.pi/agent/sessions`.
Setting `PI_CODING_AGENT_DIR` replaces that default agent home while keeping
the separate sessions override. A missing additive sessions directory does
not hide an existing default history.

OMP detection and scanning share the same profile resolver. It honors
`PI_CODING_AGENT_DIR` for the default profile, ignores that override while a
named profile is active, and lets an explicitly empty `OMP_PROFILE` select the
default ahead of `PI_PROFILE`. Existing XDG histories are found under
`XDG_DATA_HOME/omp`, or `~/.local/share/omp` when the variable is unset.
`CASS_OMP_DATA_ROOT` continues to replace the native locations.

Pi and OMP exact session-file roots select only that file, including files
under renamed native override directories. Missing or excluded selections do
not scan sibling sessions or the context's separate data directory. Source
discovery, streaming scans and completion hooks retain the selected root's
provenance, workspace mappings and OMP profile.

Pi and OMP report selected-source read failures after streaming healthy
siblings, preserving the first underlying error and the failure count. The
collecting API returns an error instead of a partial vector. Changes during
reading require a retry; changes during delivery suppress completion receipts.
Conversation and completion callback errors stop the scan immediately.

Copilot CLI, Prime Agent and Muse apply the same retry contract to their
selected transcript files. Replaced files are detected even when size and
modification time are preserved on Unix. A Copilot CLI legacy file can contain
several conversations; if it changes during delivery, the connector stops
emitting that file, withholds its completion receipt, and continues healthy
sibling files before reporting the failure.

Prime Agent retains every supported branch in file order, emitting shared
ancestors once and using the latest saved revision of a repeated native ID.
Messages carry `extra.cass.entry_id`, `parent_id`, `on_active_branch` and
`in_active_context`. Compacted-out turns and context-excluded shell commands
remain searchable; model/provider fallback follows each entry's own ancestry.
`branch_membership_known = false` marks broken active ancestry, where both
membership flags are conservative false. `omitted_branch_entry_count` is now
zero, and `inactive_branch_entry_count` counts retained historical branches.
Consumers needing the prior active-only projection should filter
`on_active_branch`; model-context consumers should filter `in_active_context`.

Prime also preserves billed empty replies, summarizer calls and native
`model_usage` operations with their own serving models and entry provenance.
Usage-only observations have empty content and `extra.cass.usage_only = true`.
Cost-only or total-only reports remain available in metadata when additive token
buckets are unknown. Auxiliary calls with incomplete model/provider attribution
retain their measured usage without inheriting the conversational model.

Prime Agent remote mirrors accept exact copied session files, selected stores
and project subtrees, and whole-home copies. The original remote selection
controls admission: missing, malformed, foreign, excluded or symlinked
selections stay empty instead of importing other histories from the transport
container. Overlapping selections retain the most specific source's provenance
and workspace mappings, consistently across discovery, streaming and receipts.

Pi and OMP also ingest individually copied JSONL sessions and subagent files
inside remote mirror containers. Selected OMP profile directories retain their
profile names in both native and XDG layouts, including legacy direct histories.
Whole-application and whole-home mirrors preserve default and named-profile
histories. Remote source identity keeps each selection scoped: missing,
malformed, excluded or symlinked selections do not scan unrelated container
histories, and a nested project name cannot change the owning profile.

Custom history stores use the same environment settings as their connectors:

| Agent | Environment settings | Detection policy |
|---|---|---|
| Gemini | `GEMINI_HOME` | Replaces the default session root; accepts a directory or an admitted `chats/session-*.json` / `.jsonl` file |
| Grok Build | `GROK_HOME` | Replaces `~/.grok`; detects both legacy `sessions` and unified `agent-host/sessions` stores. Native SQLite reading requires `grok-sqlite`. |
| Qwen Code | `QWEN_RUNTIME_DIR`, `QWEN_HOME` | Runtime directory takes precedence over the home override; detects current `projects` and legacy `tmp` stores without falling back from a missing configured root |
| Cline SDK | `CLINE_SESSION_DATA_DIR`, `CLINE_DATA_DIR`, `CLINE_DIR` | Resolves the SDK session directory in that order while keeping legacy extension histories independently available |
| Continue | `CONTINUE_GLOBAL_DIR` | Replaces the default `~/.continue` home; relative paths resolve against the process working directory, and `~` remains literal |
| Kiro CLI | `KIRO_HOME` | Replaces `~/.kiro`, including v2 `sessions/cli` and v3 `sessions/<bucket>/sess_<id>` histories; a missing configured home does not select another profile |
| OpenClaw | `OPENCLAW_STATE_DIR`, `OPENCLAW_HOME`, `OPENCLAW_PROFILE` | An explicit state directory wins. Otherwise the effective home contains `.openclaw` or `.openclaw-<profile>` for a named profile. Both JSONL and native SQLite histories follow the selected directory. |
| OpenCode | `OPENCODE_STORAGE_ROOT`, `OPENCODE_SQLITE_DB` | Keeps legacy storage and SQLite independent, with default database candidates still available |
| ZCode CLI / Desktop | `ZCODE_SESSION_DB_PATH`, `ZCODE_SESSION_DB`, `ZCODE_STORAGE_DIR` | Uses the first explicit database override, then `storage.sessionDbPath` in `cli/config.json`, then `cli/db/db.sqlite` under the storage directory; requires the `zcode` feature and a supported ZCode schema |
| Hermes | `HERMES_SQLITE_DB`, `HERMES_HOME`, `HERMES_DATA_DIR_SUFFIX` | An existing explicit database selects only that file. Otherwise reads the root and named profile databases under the configured home. The native default is `%LOCALAPPDATA%/hermes` on Windows and `~/.hermes` elsewhere. The suffix selects a separate native installation. Windows also recognizes the legacy unsuffixed `~/.hermes` store. |
| Crush | `CRUSH_SQLITE_DB` | Prefers an existing explicit global database, with the default as fallback |
| Goose | `GOOSE_SQLITE_DB`, `GOOSE_PATH_ROOT` | Resolves the database and JSONL sessions directory independently, including their default fallbacks |
| Cursor | `CASS_CURSOR_PROJECTS_ROOT` | Replaces the Agent transcript root while retaining Composer detection |
| Codebuff / Freebuff | `CASS_CODEBUFF_DATA_ROOT`, `FREEBUFF_CONFIG_DIR` | The host data root takes precedence; an absolute native config directory replaces `~/.config/manicode` (its `projects` store), and a configured but missing directory does not fall back. Relative values are ignored, as the CLI refuses them |

These remain filesystem installation probes. A configured database path must
be a file; detection does not open databases or validate their schemas. The
probes work without optional connector features, while reading each store
requires its connector's feature. Explicit detector `root_overrides` stay
restricted to the supplied paths. Reported roots are candidate locations;
passing a database file as a scan context deliberately scopes applicable
connectors to that file.

Goose and OpenCode detection also follows their connectors' platform data
directories, including `XDG_DATA_HOME` on Linux. OpenCode additionally probes
the platform configuration directory, including `XDG_CONFIG_HOME`. Existing
home-directory fallbacks and provider-specific override priorities remain
available, so detection-gated hosts can ingest relocated histories.

Hermes local home scans include every direct named profile, even when the
root database is absent. A profile conversation carries `metadata.profile`
and a profile-qualified external ID. The original Hermes ID remains in
`metadata.session_id`. Exact database and WAL selections retain their scope.

Hermes decodes native multimodal message text and OpenAI function calls from
SQLite, including JSON-encoded arguments, linked tool results and
`reasoning_content`. Message IDs preserve native journal order across clock
changes. Legacy flat tool-call records and schemas remain readable.

ZCode is a schema-aware exception: detection requires its identity, session,
message, part, session-entry and turn-usage tables with supported columns.
Its default store is `~/.zcode/cli/db/db.sqlite`. An explicit missing override
does not fall back to another profile. ZCode has no raw remote probe path,
because its database also holds private runtime and application state.

## Connectors

```rust
use franken_agent_detection::{
    Connector, PiAgentConnector, ScanContext, ScanRoot, get_connector_factories,
};
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    // Default locations for one agent.
    let ctx = ScanContext::local_default(PathBuf::from("/tmp/cass-state"), None);
    for conversation in PiAgentConnector::new().scan(&ctx)? {
        println!("{:?}: {} messages", conversation.title, conversation.messages.len());
    }

    // Every compiled-in connector, over explicit roots, streaming.
    let ctx = ScanContext::with_roots(
        PathBuf::from("/tmp/cass-state"),
        vec![ScanRoot::local(PathBuf::from("/home/me/.codex"))],
        None, // or Some(since_ms) for incremental scans
    );
    for (slug, make) in get_connector_factories() {
        make().scan_with_callback(&ctx, &mut |conversation| {
            println!("{slug}: {:?}", conversation.external_id);
            Ok(())
        })?;
    }
    Ok(())
}
```

Every connector produces `NormalizedConversation`s: `agent_slug`,
`external_id`, `title`, `workspace`, `source_path`, timestamps, `metadata`,
and `NormalizedMessage`s (`role`, `author`, `content`, `created_at`, structured
tool and skill `invocations` with `skill`/`Skill`/`load_skill`/`use_skill`
wrappers normalized via `unwrap_skill_invocations`, and the raw provider record
in `extra`). All 34 connector types (including `MuseConnector`) and scan
helpers (`canonical_connector_slug`, `ScanProgressTick`,
`unwrap_skill_invocations`, `percent_decode_utf8`) are re-exported at the crate
root. Connector-derived annotations live under `extra.cass` (for example branch
and context membership for Pi sessions, or `cass.tool_call_count` across
tool-using turns). `extract_tokens_for_agent` turns a message's `extra` into
exact API token usage where the agent records it (and an estimate otherwise)
while preserving model, provider (`anthropic`, `openai`, `google`, `mistral`,
`xai`, `moonshot`, `deepseek`, or explicit provider metadata), and
`tool_call_count` / `has_tool_calls` across all 34 connectors (including
qualified `openclaw/<agent>` multi-agent slugs and all canonical connector
aliases).

Claude print-mode captures support a result object, a verbose SDK event
array in JSON, or a completed `--output-format stream-json` run in JSONL.
The stream reader retains matching user and assistant events, subagent
ownership and terminal structured output, and records run totals separately
from message usage. Incomplete captures get no completion receipt. Ordinary
project logs remain readable while the session is active.

Claude retains measured assistant replies even when they have no readable
content, including aborted calls, cache-only consumption and later usage
corrections. These records have empty searchable text and
`extra.cass.usage_only = true`; unmeasured empty replies remain omitted.
Opaque server-tool payloads stay elided. Flat JSON snapshots use their reply
and request IDs for the same usage reconciliation as native and compact logs.

Claude Code session files of **32 MiB or larger** retain compact metadata in
`extra.cass` instead of duplicating the full raw record. Reply identifiers are
preserved as strings at these locations:

| Identifier | Raw `extra` | Compact `extra` |
|---|---|---|
| Message ID | `message.id` | `cass.message_id` |
| Request ID | `requestId` | `cass.request_id` |

Claude Code can repeat a reply's full token usage in multiple content-block
records. Compaction does not merge or remove normalized messages, and token
extraction is per record. Consumers aggregating usage should count each
identified `(message_id, request_id)` pair once within a conversation.
Compaction omits missing or non-string identifiers. Records without both
nonblank identifiers must not be merged under a shared default key.
Compaction retains the model, usage, tool-call count, and existing attachment
metadata without retaining the raw message content a second time.

For conversation-level accounting, `summarize_conversation_usage(&conversation)`
returns separate `api` and `estimated` token totals. It counts a Claude
reply/request pair once, across raw and compact records and connector aliases.
The latest usable value of each counter wins: partial updates keep earlier
buckets, while explicit zero and downward corrections replace earlier values.
A reply with measured usage also covers its content blocks without counters.
Missing, blank or non-string identity fields leave records independent.

Producer-suppressed rows contribute neither usage nor estimates. Signed ledger
adjustments, including Bonsai refunds, remain signed. Unknown counters remain
`None`, explicit zero remains `Some(0)`, and integer overflow is returned as an
error. `TokenTotals::total_tokens()` sums the four additive buckets; thinking
tokens remain a separately reported subset. The summary's record counts explain
how many observations were measured, estimated, suppressed, duplicate or
unmeasured.

```rust
use franken_agent_detection::{NormalizedConversation, summarize_conversation_usage};

fn show_usage(conversation: &NormalizedConversation) -> anyhow::Result<()> {
    let usage = summarize_conversation_usage(conversation)?;
    println!("Recorded API tokens: {:?}", usage.api.total_tokens()?);
    println!("Content estimate: {:?}", usage.estimated.total_tokens()?);
    Ok(())
}
```

Content estimates are not additional billable API calls. Keep them separate
from recorded usage, and do not add conversation-wide metadata totals to the
message summary. A conversation can span several models; this API makes no
single-model attribution.

Beyond `scan`:

| API | Purpose |
|---|---|
| `discover_source_files` | Pre-parse list of the files a scan will read (role, origin, size/mtime), so hosts can mirror sources before parsing |
| `scan_with_callback` / `supports_streaming_scan` | Emit conversations incrementally instead of materializing the corpus (supported by all 34 connectors) |
| `scan_with_source_boundaries` / `supports_source_boundaries` | Resumable ingestion: a pre-parse skip predicate and a per-source completion event (with required sidecars such as SQLite WALs), available when complete reconstruction sources can be certified |
| `UnreadSources` (`error.downcast_ref::<UnreadSources>()`) | What a failed scan left out after delivering every other source: `changed` lists sources written, replaced or removed while the scan read them, which the next scan reads; `failed` counts all others |
| `scan_with_source_groups` / `supports_source_groups` | Resume from the current transcript and all selected dependencies, including optional files that appeared since the previous scan |
| `ScanRoot::remote` + `Origin` + `with_mirrored_source_path` | Scan synced copies of remote machines across all 30 store-based connectors (`ScanRoot::mirrored_store`), keeping host provenance |
| `ScanRoot::with_rewrite` / `with_agent_rewrite` / `with_mapping` (`apply_workspace_rewrite`) | Rewrite remote workspace prefixes (`from -> to`, optionally scoped to canonical agent slugs/aliases) and record `metadata.cass.workspace_original` across all 34 connectors |
| `ScanContext::with_progress_tick` (`progress_tick`) | Host stall-watchdog liveness callback (`cass#373 Variant A`), invoked per scanned source/session across all 34 connectors |
| `CASS_EXCLUDE_PATHS` | Comma/newline-separated files or directories that all 34 connectors skip before opening or parsing them. Entries match whole path components; relative, `..` and symlinked spellings of an existing directory match too. Exact Codex JSONL exclusions cover both the plain and compressed (`.jsonl.zst`) representation |

Factory, Kimi and OpenHands support group checkpoints through
`SourceGroupHooks`. Kiro also supports them without `kiro-sqlite`, and Qwen
without `qwen-managed`. In those two feature builds the respective connector
streams normally because reconstruction can depend on other stores or
resources identified during parsing.

Save the entire serializable `SourceGroup` from `on_group_complete` alongside
the committed conversations. In `should_scan_group`, skip only when the new
group equals the saved value. Adding a new event, replacing a settings file
or removing a sidecar invalidates the previous group. Shared state belongs
to every dependent session. Use `since_ts: None` for a full membership check
and invalidate checkpoints when the connector version, mappings or scan
configuration change. The comparison uses filesystem metadata. Explicit
file candidates may be rejected during parsing. Empty, skipped, failed and
unstable groups get no completion. Single-source hooks keep their existing
behavior.

Workspace rewrites use literal path prefixes with separator boundaries. The
longest applicable prefix wins; equal prefixes keep the first applicable rule
in the supplied order. Absolute, relative, drive-relative and UNC prefixes stay
distinct, and the unmatched suffix retains its original spelling. The cached
rewrite path follows the same rules as `PathMapping::apply`, including when a
caller edits the public `ScanRoot::workspace_rewrites` list after a scan.

Aider accepts an exact `.aider.chat.history.md` as its scan context, including
an intentionally selected archived copy. A missing exact file yields no
history. Directory contexts keep the existing Cass state-directory fallback,
but names such as `cassie` and `cassette-player` remain scoped to that
directory. Aider's native `AIDER_CHAT_HISTORY_FILE` selects a single file,
including a custom filename or a relative path from the working directory.
`CASS_AIDER_DATA_ROOT` takes precedence over the native setting, and explicit
scan roots limit both to the selected scope. Overlapping roots share one
history, with the most specific selection supplying its origin and workspace
mapping.

Aider histories larger than 100 MiB remain readable when each individual launch
fits within that bound. A first pass validates the text and resolves launch
boundaries, including examples inside balanced Markdown fences. The connector
then reads and delivers one launch at a time. The reader buffers one launch and its messages,
alongside a list of launch offsets. Invalid UTF-8 or an oversized launch suppresses the
entire file's delivery and completion. File changes or read failures require a
retry, and long reads report progress during both passes.

The `copilot` / `github-copilot` connector reads VS Code chat stores and
extension exports. Copilot CLI histories belong to `copilot_cli`, including
when both connectors scan one supplied home directory. Detection and source
discovery use the same ownership split. Supplied VS Code session files and
native store containers remain scoped to that location, including empty or
missing stores; they do not fall back to unrelated live histories.

Native VS Code sessions are delivered one source at a time. A file read failure
or a file change during reading or delivery requires a retry after healthy
siblings have streamed; callback errors stop immediately. Generation priority,
extension/native deduplication, and workspace rewriting remain in effect.

Native VS Code sessions treat their owning `workspace.json` as an optional
reconstruction dependency. A newer sidecar refreshes its sessions even when
the transcripts are unchanged. Exact sidecar selections, including deletion
notifications, stay scoped to that owner and preserve the event root's
provenance and workspace rewrites. Detecting an already deleted sidecar needs
such a notification or a full scan. Excluded sidecars are neither read nor used
for freshness. Changes to admitted metadata during reading or delivery require
a retry, including creation of a previously absent sidecar.

VS Code append-log sessions can exceed 100 MiB in aggregate. Mutation replay
retains the current session state and current log record, preserving the final
snapshot and subsequent edits without keeping the raw journal in memory.
Each record retains its 100 MiB limit, the opened file length bounds the read,
and long reads report progress. Flat JSON snapshots retain their whole-document
size limit.

Native VS Code requests retain explicit image, file, directory and pasted-code
attachments from `variableData.variables`, including attachment-only prompts.
Searchable placeholders and compact `extra.cass.attachments` descriptors keep
the native variable order and index; pasted code appears once in the message.
Binary payloads, resource values, URLs and provider metadata are not copied.
Omitted-context markers distinguish saved user attachments from context sent
to the model. Hidden requests remain hidden, and fallback titles prefer the
first authored prompt over earlier attachment-only turns. The same projection
applies to JSON sessions, replayed append logs and enabled legacy SQLite stores.

Copilot CLI Chronicle logs use `session.start.data.sessionId` for conversation
identity and `data.context.cwd` for the initial workspace. Envelope event IDs
remain in message metadata. Native tool completions retain detailed output,
ordinary output and failure explanations as tool messages, with call-ID links
and agent-scoped tool names. Requests count as invocations once; execution
notifications do not count again. Native deltas and ephemeral telemetry are
excluded from the searchable timeline, while legacy top-level event aliases
and explicit tool/system roles remain supported.

Native CLI JSONL histories can exceed 100 MiB, including archives reached through
their journal links. Each physical record remains bounded to 100 MiB, and reads
use the opened file's length with progress reporting and source-change checks.
Histories of at least 32 MiB across the linked chain retain compact extras:
identities, attribution, usage, decisions and attachment descriptors. Full
message text, readable reasoning and tool arguments remain in their normalized
fields; duplicate content and encoded attachment payloads are discarded.
Smaller histories retain their original raw extras.

Durable `human_response.recorded` events preserve free-form answers, form
submissions and plan reviews. Direct human responses become user messages.
Automated and unattributed responses become system messages. For plan reviews,
the message includes the recorded decision, applied action when available, and
review feedback. The actor and request ID remain in `extra.data`, and
`extra.cass.referenced_tool_call_ids` links the response to the tool that
requested it. Raw extras in smaller histories also retain the original question.

Readable `assistant.message.data.reasoningText` remains searchable, including
reasoning-only turns and replies containing tool requests. A native
`assistant.reasoning` event keeps its position and identity; identical fallback
text is omitted only when the agent and nonblank API call ID establish the
same response. Different or unknown call/agent identities remain independent.
Opaque and encrypted reasoning fields do not become searchable text.

Native Copilot responses retain whole-turn output usage after append-log replay,
once per assistant response. Valid `modelTotals` take precedence over saved
`completionTokens`, including explicit zero totals. Per-model input, cache and
output counters are retained in `extra.cass.model_totals`; only output is
normalized as API usage because the saved input/cache relationship differs
between backends. Latest-call prompt counts and session-wide credits are not
added. Mixed-model turns retain their individual model labels without being
attributed to the selected model alone. Invalid or overflowing totals do not
fall back to an older saved count.

Cline and Roo Code read tasks from their own extension stores. On a remote
development host, look under `~/<server>/data/User/globalStorage`. The supported
server directories are `.vscode-server`, `.vscode-server-insiders`,
`.cursor-server`, `.vscodium-server`, and `.vscodium-server-insiders`.
The extension directories are `saoudrizwan.claude-dev` for Cline and `rooveterinaryinc.roo-cline` for
Roo Code. A copied remote home can contain both extensions. A selected copy of
an individual task or tasks directory keeps that narrower scope.

Both extensions prefer `tasks/<taskId>/ui_messages.json`. In a named Cline
store the next choices are `claude_messages.json` and then
`api_conversation_history.json`. In a named Roo Code store the API history takes
precedence over `claude_messages.json`. The normalized `history_format` field
records whether the selected transcript uses the UI or API format.
Legacy direct `<store>/<taskId>` layouts remain supported. Exact transcript
files, task directories, `tasks` directories and extension roots keep their
scope, and overlapping roots share one task selection. Native `ask` / `say`
records expose user, assistant and tool roles while preserving their raw
subtypes.

Changes to legacy `task_metadata.json` re-read the complete task. Exact native
metadata creation, update and deletion events select only their owning history,
including removal of an old title or workspace. Specific file events retain
their provenance and workspace mappings across overlapping directory aliases.
Source changes during admission or reading require a retry; read failures are
reported after healthy selected tasks have streamed, and consumer cancellation
stops immediately. Malformed JSON and oversized snapshots retain their existing
skip and migration-fallback behavior.

Cline also reads version-1 SDK lead-session snapshots at
`~/.cline/data/sessions/<id>/<id>.messages.json`, together with their neighboring
`<id>.json` manifests. `CLINE_SESSION_DATA_DIR` selects the sessions directory;
otherwise `CLINE_DATA_DIR/sessions`, `CLINE_DIR/data/sessions`, and the default
location apply in order. Overrides are trimmed literal paths without tilde
expansion. Explicit roots stay scoped. Source discovery includes the required
manifest, and a change to either file re-reads the complete session. Snapshot
order, message IDs, model identity, thought text and readable tool activity are
preserved in compact normalized messages without duplicating binary payloads.

When an SDK migration and its original Cline UI history are both in the supplied
scope, the connector uses the original history followed by the resumed SDK
turns. The copied cumulative usage before the native resume marker is counted
once. Matching respects source origin; standalone SDK copies keep their saved
history. SDK teammate/child artifacts and model-context compaction files are
not imported as separate conversations.

Cline captures selected transcript and metadata revisions before reading
migration manifests, and checks them again before parsing, after parsing and
after every successful consumer callback, including the last. Native timestamp
precision and available filesystem identity detect changes that a millisecond
mtime and file size alone can miss. Newly created optional metadata and changes
to a task's preferred UI/API transcript also require a retry; exact transcript
selections keep their explicit choice. Healthy sibling tasks still stream after
a source failure, and consumer cancellation stops immediately.

These checks enumerate stores once and recheck only admitted dependencies and
the selected task's native filenames. Cline does not advertise durable
source-group or source-boundary receipts: companions or aliases created outside
the admitted set are discovered on a subsequent scan.

Cline token extraction reads recorded `tokensIn`, `tokensOut`, `cacheWrites`
and `cacheReads` from request, deleted-request and subagent usage rows. These
are four independent buckets. Legacy request start/finish pairs retain all
transcript rows, with final counters attached to the start row under
`extra.cass.token_usage`; the finish row returns `TokenDataSource::Suppressed`
and contributes neither API usage nor an estimate. Only the four counters
are attached, without copying request payloads. Explicit zero and partial
counts remain API data; invalid fields and ordinary transcript text retain
the estimation fallback. The existing 100 MB task-file cap is unchanged.

SDK metrics use a different convention: `inputTokens` includes cache reads and
writes. Extraction separates the valid cache buckets while preserving the full
input total. Only assistant metrics count as API usage; SDK display-only
messages contribute neither usage nor estimates. Manifest-wide counters are
not added to per-message metrics.

Exclusion entries are literal paths, without shell or tilde expansion. An unset
or empty `CASS_EXCLUDE_PATHS` leaves scans unrestricted. Invalid Unicode,
unresolvable entries, or relative entries without a usable working directory
return an error from all 34 connectors' scan and discovery methods before
source hooks or parsing. All 34 connectors support streaming callback scans
(`supports_streaming_scan() == true`), workspace path rewrites
(`ScanRoot::with_rewrite`), and progress liveness ticks
(`ScanContext::with_progress_tick`). Connectors with independently certifiable
reconstruction sources expose per-source lifecycle boundary hooks (`supports_source_boundaries() == true` via
`scan_with_source_boundaries()`). The cross-source connectors `cline`, `copilot`,
`cursor`, `opencode`, and `qwen` correlate or deduplicate across files/DBs.
`antigravity`, `codebuff`, `crush`, `devin`, `factory`, `goose`, `grok`, `hermes`,
`kimi`, `kiro`, `openhands`, and `shelley` also depend on metadata, WAL, or event files that can appear after indexing. These connectors report
`supports_source_boundaries() == false` and use the streaming fallback without
consulting incomplete resume receipts. OpenClaw also uses this fallback when
`openclaw-sqlite` is enabled: native session ownership spans SQLite and migrated
JSONL histories, and a WAL may first appear after a database-only scan.
OpenClaw builds without that feature retain JSONL completion hooks.
A host that caches per session can call `HermesConnector::read_store`, which
delivers only the sessions of a local store that changed since its last read.
Pi and OMP likewise use the streaming fallback when `pi-sqlite` is enabled,
because a SQLite WAL may appear after an initial database-only scan. Their
JSONL-only builds retain source-boundary hooks. Pi durable also uses the
streaming fallback when `pi-durable` is enabled. SQLite exclusions cover the
whole database/WAL/SHM source, including excluded sidecars that do not yet exist.

Pi durable JSONL discovery includes the active, committed `pi.agent` documents
required to reconstruct each `main.jsonl` store, without importing task state
or unrelated application documents. Document-only repairs refresh the history
even when the main log is unchanged. Exact document and WAL events, including
deletions, remain scoped to their owning store and retain source provenance
and workspace rewrites. In JSONL-only builds, completion receipts include all
required document fingerprints. Torn or corrupt primary logs, missing or
excluded documents, and missing latest committed document revisions retain
useful transcript prefixes and diagnostics but never authorize a resume skip.
JSONL source changes or actual read failures require a retry after healthy
selected stores have streamed; consumer errors stop immediately. SQLite reads
retain their coherent transaction behavior.

Devin and Shelley select changed histories from database/WAL freshness and
reconstruct complete conversations in a coherent read transaction. Historical
corrections remain visible even when session and message timestamps stay old.
Callback scans deliver one conversation before reconstructing the next;
consumer errors stop immediately, while source failures are returned after
healthy selected stores have streamed. Exact database and WAL events retain
their source scope and workspace rewrites, and database/WAL/SHM exclusions apply
before opening the store. Devin's standalone `extract_from_sqlite(db, since_ts)`
helper retains its existing session-time filter for compatibility; the connector
scan APIs use commit freshness. Shelley continues to reject remote SQLite copies.

Cursor likewise selects `state.vscdb` histories using database/WAL freshness
and reconstructs complete Composer and legacy chat conversations inside one
read transaction. It emits one conversation before loading the next payload,
and returns actual database or bubble-query failures after healthy stores have
streamed. Exact DB/WAL events, including removed WALs and copied-file events,
retain scope and workspace rewrites. Database/WAL/SHM exclusions cover the
whole source, and marked SQLite mirrors do not scan unrelated Agent transcripts.
Composer IDs deduplicate within `origin.source_id`, so equal IDs from different
hosts remain independent. SQLite conversation metadata includes its origin.

Cursor Agent history is available with the base `connectors` feature, without
SQLite dependencies; the `cursor` feature adds Composer and legacy database
histories. Agent history includes legacy flat text and JSONL files, current nested
transcripts, and delegated histories under `<parent>/subagents/<child>.jsonl`.
Flat `agent-transcripts/<id>.txt` sessions retain prompts, replies, visible
reasoning, tool calls with their recorded arguments, and tool output. When
both formats are selected for the same session in one project, JSONL takes
precedence. Selecting the text file itself reads its original history.

Agent JSONL and legacy text histories can exceed 100 MiB in total. JSONL
records are normalized as they are read, retaining only per-record parsing
state alongside the complete conversation. Each physical line and legacy
text section remains bounded to 100 MiB. Reads are bounded to the opened
file's length and report byte progress, including CLI transcript ownership
probes during discovery. Transcript and workspace-metadata changes still
require a retry after healthy siblings have streamed.

Cursor's native user prompt wrapper supplies the searchable prompt and title.
When the wrapper carries a local time and UTC offset, the connector dates the
user message to that recorded minute. Explicit message timestamps take priority.
Session bounds use recorded message times and fall back to file modification
time when none are available.
Child conversations use `<parent>/subagents/<child>` identities and retain the
native child and parent IDs, so a divergent top-level copy or a same-named child
under another parent stays independent. Exact files, selected subtrees, and
copied remote histories keep their scope, origin, and workspace mappings.
With the `cursor` feature, the connector also reads Cursor CLI's resumable
`chats/<workspace-hash>/<session-uuid>/store.db` when a readable transcript
for that native ID is absent from the selected origin. It follows the active
turn index in one read transaction and checks referenced SHA-256 digests.
User prompts, assistant replies and visible reasoning retain their recorded
order and available timestamps. Model-context snapshots and unreferenced
blobs stay outside the conversation. The raw database can hold file contents
and an encryption key. A pre-copied database can be selected explicitly;
use readable transcripts for remote file collection.

Project metadata changes and deletion watches refresh their owning transcripts;
`CASS_SKIP_SUBAGENTS` excludes delegated histories before reading transcripts.

OpenCode uses database/WAL freshness to replay complete native 1.x and 2.x
histories, including corrections whose session timestamps remain old. One read
transaction inventories native session IDs and streams one conversation before
loading the next. Unchanged stores still establish native ownership without
decoding message payloads, and empty native sessions suppress stale migrated
copies. Ownership follows `origin.source_id` across native databases and legacy
JSON, keeping separate sources independent. Selected provenance and workspace
rewrites agree with that ownership. Consumer cancellation stops immediately;
native read failures are reported after healthy sources stream, without making
the failed store's adjacent migration leftovers authoritative.

All 30 store-based
connectors resolve remote mirror containers via `ScanRoot::mirrored_store`
(the remaining 4 project/explicit-root connectors — `aider`, `chatgpt`,
`grok_bot`, and `pi_durable` — scan project directories, single files, or OS
application caches directly). Absolute exclusion entries remain usable without a
working directory. The existing infallible Pi `discover_sources` and durable
`store_diagnostics` helpers log invalid-policy errors and return no sources;
`pi_wire::try_discover_sources` exposes the discovery error to direct callers.

Amp, Clawdbot, Cline, Copilot CLI, Kiro and Muse treat explicit remote source
metadata as authoritative. Missing, malformed, foreign or symlinked selections
do not scan unrelated histories in the mirror container. Valid provider stores,
selected subtrees and recognized Linux, macOS and Windows home mirrors retain
their scope. Individually copied session files select only the admitted file;
Cline, Muse and Copilot CLI retain their original remote parent identity when
using parent-derived fallback IDs. Cline task directories named `settings` or
`settings.json` remain isolated, and Clawdbot exact-file roots do not expand to
sibling sessions.

Continue, OpenClaw and OpenCode likewise keep explicitly identified remote
copies scoped to their selected stores, subtrees or files. Invalid selections
do not fall back to native-looking transport siblings. OpenCode remote scans
also exclude the context's separate local data directory. OpenClaw copies of
individual agent or session directories preserve the remote agent name, and
selected SQLite copies do not admit neighboring legacy transcripts. Recognized
whole-home copies retain their provider layouts within the selected copy.

Claude Code, Factory, Kimi, Kiro, Clawdbot, Vibe, OpenClaw, Muse, Grok, Prime and
Gemini stop reading a transcript after an underlying I/O error and discard its
incomplete contents.
Their JSONL readers still skip individual malformed JSON or invalid UTF-8
records and retain later valid records. The shared line reader buffers only
the current line and adds no full-transcript copy. `JsonlLines::new` limits each
physical line to 100 MiB, including its line terminator, while accepting larger
finite histories made of smaller records. An oversized line returns a terminal
`InvalidData` error and discards the incomplete conversation.

Codex streaming scans continue through healthy sibling rollouts after a source
cannot be opened, fails its read budget, contains an incomplete tail, or changes
while being read. Failed sources emit neither partial conversations nor
completion receipts. After delivering healthy sources, the scan returns one
source error with a failure count and its original error chain so the host can
retry. Conversation and completion callback errors stop immediately.
The collecting `scan` API still returns an error if any selected source failed.

Codex paginated histories also import native `event_msg/item_completed` records:
user and assistant messages, reasoning, plans, hook context, tool invocations
and readable results. Mixed raw/completed histories reconcile matching native
item or call identities within their owning thread and turn; repeated text in
independent turns remains separate. Raw tool arguments and completion metadata
survive that reconciliation, including the large-rollout compaction path.

Raw Codex rollouts also retain built-in web search, local-shell execution and
tool-search activity. Calls keep their native IDs and structured arguments;
readable tool-search results become tool messages with their recorded call
links when present. Results without a call ID remain independent. Hosted web
item IDs remain distinct from tool call IDs, so raw and completed projections
can reconcile without joining unrelated calls.

Native Codex `token_usage_record` entries retain each response's usage once,
with its sampled model, including reasoning-only and usage-only responses.
Turn/thread cumulative totals are excluded. Cache reads and cache writes are
separated from inclusive input, and reasoning remains a subset of output, so
aggregate counts do not double-count either. Legacy token-count notifications
remain supported without replacing an explicitly identified native response.

`JsonlLines::with_byte_limit` also supports a whole-source raw-byte budget
when a format requires one. Streaming connectors can instead bound input to
the opened file's length while retaining the independent physical-record limit.
Skipped invalid UTF-8 records consume these budgets too. Overflow consumes at
most one probe byte and stops without draining the source or certifying a
truncated read as successful.

Clawdbot and Vibe accept exact transcript files and native session subtrees,
including watcher selections and archived copies. Discovery, streaming and
source completion use the same selected scope. Native session identities stay
stable when selecting an entire store, a nested directory or one transcript.
Missing and excluded selections remain scoped. Vibe also reads individually
copied `messages.jsonl` files and complete home mirrors while preserving the
original remote session identity, origin and workspace mappings.

Vibe retains native assistant turns containing only reasoning or tool calls,
as well as ordinary text. Tool names and call IDs are exposed through
`invocations`; JSON-encoded arguments up to 64 KiB become structured values.
Larger arguments remain in the original `extra` record, and opaque reasoning
and image payloads do not enter searchable content. Each source row remains
one normalized message. Per-message token usage remains estimated because
Vibe stores its API counters separately as cumulative session statistics.

Vibe also reads the native `metadata.json` beside each transcript. Valid
metadata supplies the full session ID, saved title, recorded workspace,
parent session and session-level time bounds when message timestamps are absent.
Cumulative counters are retained under `conversation.metadata.usage`; they are
never copied onto individual messages. The selected model stays session-level
metadata. System prompts, private configuration and tool schemas are omitted.
Missing, malformed, foreign or oversized optional metadata preserves the
readable transcript and its existing fallbacks.

Metadata changes participate in incremental discovery and source completion.
Both source fingerprints are checked before a resume skip, so newly created
metadata refreshes an older transcript-only receipt. An exact `metadata.json`
watch event refreshes only its owner, including after deletion. Complete
session copies preserve metadata and workspace mappings; an individually
copied transcript keeps its original source identity without importing
neighboring metadata. The schema follows the pinned
[Vibe session types](https://github.com/mistralai/mistral-vibe/blob/4ae5c5955da8e761318916bdb1a7f46f0b50c7d0/vibe/core/types.py)
and [session writer](https://github.com/mistralai/mistral-vibe/blob/4ae5c5955da8e761318916bdb1a7f46f0b50c7d0/vibe/core/session/session_logger.py).

Similarly, Crush and Muse record API token counters at the session level in
`conversation.metadata` (`prompt_tokens`/`completion_tokens` for Crush;
`usage.input_tokens`/`output_tokens` for Muse), so per-message token extraction
preserves model and provider metadata while falling back to content estimation
rather than duplicating session totals across assistant turns. OpenCode 1.x
(SQLite and flat-file JSON) and 2.x (`session_v2`/`session_message`) preserve
per-message `modelID`, `providerID`, `tokens` (`input`, `output`, `reasoning`,
`cache.read`, `cache.write`), and `cass.tool_call_count` on `extra`, surfacing
positive API token counts via `extract_tokens_for_agent("opencode", ...)` and
falling back to content estimation for zero-initialized `Tokens::default()`
blocks. Aider and Grok Bot also extract structured `NormalizedInvocation`
entries (such as Aider `#### /run` / `#### /git` / `#### /test` commands and
Grok Bot `tool_calls` / `tool_use` / `function_call` blocks) alongside
per-message model and `cass.tool_call_count` metadata.

Codebuff / Freebuff selects each `chat-messages.json` together with its admitted
optional `run-state.json`. Metadata-only changes refresh the complete chat;
exact state creation, update and deletion events remain scoped to that chat.
Native project, chats and individual chat directories are valid selections.
Overlapping and aliased roots share a physical chat identity and keep the most
specific event's provenance and workspace mappings. Excluded state is neither
read nor used as a freshness signal, so it cannot supply workspace or context
token estimates. State created after source selection is picked up by the next
scan. This connector uses the streaming boundary fallback because a
transcript-only receipt cannot certify optional metadata that appears later.

Native chat arrays can exceed 100 MiB in total. The reader projects one bounded
message at a time and moves it into the normalized history without retaining a
second raw copy of the entire array. Each message keeps a 100 MiB limit, reads
stop at the opened source's byte length, and byte progress continues during
large records. Malformed or duplicate final records reject the complete chat.
The selected transcript and admitted state are checked before and after parsing
and through the final consumer callback. Changed sources require a retry after
healthy sibling chats have streamed; consumer cancellation stops immediately.

Whole-home SSH mirrors also retain the shared Codebuff / Freebuff store inside
its selected copied home. Retained home basenames and explicit contents-only
copies preserve source provenance and workspace mappings. Missing, malformed
or symlinked selections do not fall back to unrelated container histories;
exclusions still apply to the home, transcript and optional state separately.

Continue reads IDE and CLI snapshots from
`~/.continue/sessions/<sessionId>.json`, or `CONTINUE_GLOBAL_DIR/sessions`.
Explicit home, global-home, session-directory and exact-file scopes stay
isolated; overlapping local aliases yield each source once. Remote copies
reject symlinked selections and transcript leaves. Their original source
identity stays authoritative for native file-watch events, and overlapping
selections retain the most specific provenance and workspace mappings. The native
session ID must match the filename. The connector supports callback streaming,
source discovery and per-source completion hooks. Invalid or interrupted
snapshots never authorize a resume skip. The shared `sessions.json` list is
not a transcript and is not required to reconstruct a session.

Continue bounds each source read to 100 MiB. Craft bounds each physical JSONL
record to 100 MiB and reads histories of any total size up to their opened
snapshot length. Both detect replacement or modification around parsing and delivery. Selected-source I/O failures and
changed snapshots require a retry after healthy sessions have streamed; the
collecting API never returns a partial success. Failed or changed sources emit
no completion receipt. Skipped sources remain no-ops, and consumer errors stop
traversal immediately. Malformed or unsupported formats retain their tolerant
skip behavior.

Continue also reads archived Python IDE sessions. It reconstructs visible prompts,
replies and step errors from `session_state.history` and earlier
`history.timeline` files. When a timeline includes `session_info.date_created`,
the importer preserves its original session start time.

Continue preserves ordered text, reasoning, tool calls, tool results and message
IDs. IDE tool-result rows take precedence over their duplicate copies in
`toolCallStates.output`; CLI inline results are emitted as tool messages. Typed
reading skips duplicated editor state, prompt/completion logs, retrieved context
and image payloads. Tool arguments up to 64 KiB become structured values;
larger arguments are omitted from normalized metadata. The original source
file remains available through source discovery. Native snapshots do not
record message timestamps, so those fields remain unset.

Continue usage is attached once to its assistant message, including replies
with multiple text blocks or no text. Recorded completion tokens and input
without cache activity are exposed as API counts. Cache-bearing prompt totals
remain in compact metadata because the IDE's legacy Anthropic adapter and the
CLI's provider adapters use different input/cache conventions. Display model
aliases are kept separate from actual model IDs. Session-wide usage stays in
conversation metadata and is never added to per-reply counts. These contracts
follow the pinned [Continue session writer](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/core/util/history.ts)
and [CLI history service](https://github.com/continuedev/continue/blob/5522c6f44ca0ac3528b37244818fbfa39b5af470/extensions/cli/src/services/ChatHistoryService.ts).

Amp exposes its native per-assistant `inputTokens`, `outputTokens`,
`cacheCreationInputTokens` and `cacheReadInputTokens` as four disjoint API
buckets. Combined `totalInputTokens`, context limits, debug calls and thread
ledgers are not additional usage. Native streaming updates replace the saved
assistant snapshot, so multiple content blocks still contribute one observation.
Usage-only replies and explicit zero counts survive ingestion, and native
message IDs and timestamps remain available. The mapping is verified against
the vendor's [published CLI artifact](https://registry.npmjs.org/@sourcegraph/amp/-/amp-0.0.1768996903-g592a3a.tgz)
and [documented stream schema](https://ampcode.com/docs/cli/streaming-json).
Cross-conversation fork reconciliation remains the consumer's responsibility:
Amp can retain a stale fork index after edits and reuse descendant message IDs,
so those fields alone cannot safely suppress copied usage.

Amp discovery reports unreadable selected subtrees. During streaming, directory
traversal failures remain retryable errors after healthy sibling threads have
been delivered. Excluded subtrees are pruned, and consumer cancellation stops
immediately even when an earlier source has failed.

Kimi's Python wire reader retains delegated prompts, reasoning, tool calls,
tool results and replies carried by native `SubagentEvent` envelopes. Relayed
messages stay in the parent's event order and carry bounded
`extra.cass.subagent` lineage, without copying the enclosing event or inline
media. Interleaved and nested agents keep separate step usage. The native
`subagents/<agent>/wire.jsonl` histories use session-qualified agent IDs and
share the owning session's admitted state metadata.

Relayed usage is informational at `extra.cass.subagent.token_usage`.
Relayed messages contribute no additive token or tool-call counts, including
when only the parent log is selected; the native child logs are the accounting
sources. This prevents duplicate charges when both copies are indexed. Relay
nesting and active accounting state are bounded while accepted message history
is retained. Malformed relays do not discard later parent events.

Kimi discovery and scanning select the same transcript and optional state files.
A change to `state.json` refreshes its owning session and directly persisted
agents, including Python subagents. Exact state-file events also refresh after deletion. Exact
`wire.jsonl` roots stay narrow, and explicit roots exclude unrelated histories
in the context's data directory. Excluded state files are neither discovered
nor read and do not affect incremental freshness. Overlapping roots retain the
most specific source's provenance and workspace mappings, including directory
aliases. Qualified agent-subtree mirrors cannot borrow state metadata from
outside the copied scope. Metadata-file events skip nested symlinked transcripts
and agent directories, matching ordinary directory scans.

With the `kiro-sqlite` feature, Kiro can read classic CLI conversations directly
from a native `kiro-cli/data.sqlite3` store. It reads the directory-scoped
`conversations` and `conversations_v2` tables in a read-only transaction.
The stored directory identifies the workspace. An exact database or WAL event
selects that store. Raw-database discovery omits this mixed-use database,
which also holds account and shell state.

Kiro CLI 1.x saved conversations can be imported by selecting the exported JSON
file directly. The importer recognizes the native paired history and the
`kiro_default` profile with corroborating Kiro metadata. It recovers prompts,
assistant replies, structured tool calls and results, and a pending user turn.
Messages outside the active model context remain searchable. The saved display
transcript, injected context and environment variables are omitted. An exported
file from a custom profile can lack the information needed to identify Kiro.

Kiro's supported v2 JSONL store follows `KIRO_HOME/sessions/cli`, including
renamed profile copies, their session directories and exact transcript files.
The native override was introduced in [Kiro 2.3](https://kiro.dev/changelog/cli/2-3/).
JSON metadata sidecars, source provenance and existing message projection are
preserved alongside the newer V3/KAS format.

Kiro V3 histories use `sessions/<workspace-bucket>/sess_<id>/messages.jsonl`
with `session.json` metadata. The connector reads native user messages, visible
assistant replies, structured tool calls and tool results, retaining native
timestamps, titles, workspace paths, model identity and source provenance.
Both generations can coexist, and V3-only profiles work without a legacy
`sessions/cli` directory. Copied homes, selected buckets and sessions, and exact
transcript or metadata files retain their selected scope. A selected copied
profile never falls back to another live `KIRO_HOME` profile.

V3 uses archive semantics: physical message order and repeated envelope IDs are
preserved, including readable dialogue before summarization tombstones. Control
events remain available in `metadata.kiro_v3_events`; reasoning and bootstrap
context are excluded from visible dialogue. The native layout and record
contract follow the [official KiroCrew integration](https://github.com/kirodotdev/KiroCrew/tree/3a0114a4d61d6ce7312338ef704a0a9294c5e6cf).

Exact Kiro `<session>.json` metadata events refresh only the matching JSONL
transcript, including when the metadata file has been removed. Directory scans
consider changes to both admitted files. Excluded metadata cannot supply a
title, workspace, model or freshness signal. New metadata cannot be hidden by
an earlier transcript-only receipt; the boundary API uses the streaming
fallback. Overlapping and aliased roots preserve the selected source's origin
and workspace mapping.

V3 `session.json` events likewise refresh only their owning `messages.jsonl`,
including metadata deletion. Transcript and metadata snapshots are validated
around parsing and delivery; changed sources and byte-limit failures remain
retryable while healthy sibling sessions continue streaming.

Gemini, Qwen and Kiro report selected transcript read failures after delivering
healthy sessions, preserving the first underlying I/O error and failure count.
Sources changed or replaced during a scan require a retry; collecting scans
cannot return a successful partial result. Callback cancellation takes effect
immediately. Gemini withholds completion for changed sources, while Qwen and
Kiro retain their conservative streaming boundary fallback. Malformed records
and invalid UTF-8 content keep their established tolerant parsing behavior.

Gemini keeps media-only turns with searchable labels such as
`[image: image/png]`. Mixed messages keep their text. Supported parts have
compact descriptors in `extra.cass.attachments` without inline media bytes
or file URIs. Visible prompts take precedence over expanded model input.

Gemini CLI JSONL sessions are replayed into their final message history.

Native main and subagent journals can exceed 100 MiB in aggregate; each physical
record remains bounded, and reads are limited to the opened source's length.
Repeated message versions are discarded during replay, so a long append log
does not retain every superseded payload. Legacy whole-document JSON sessions
retain their existing size limit.
Repeated native message IDs replace earlier versions in place; `$patch`
updates content and tool results, removes messages, or reorders surviving
IDs. `$rewindTo` removes its target and later messages, while `$set.messages`
replaces history with an authoritative checkpoint. Optional-kind metadata
headers and legacy messages without IDs remain supported. Replay keeps one
payload per surviving ID, and the existing 32 MiB metadata compaction
threshold is unchanged.

Gemini delegated histories under `chats/<parent-session>/<agent>.jsonl` are
also imported, including when only a child transcript is selected. Parent and
raw agent IDs remain separate metadata and form a stable combined identity.
The native header must agree with the filename, and replay cannot switch the
owning session or project. Subagent workspace directories, thought summaries,
tools and usage use the same replay and extraction paths as main histories.
Exact file selections, remote provenance, workspace rewrites, exclusions and
source completion checks remain scoped to the selected transcript;
`CASS_SKIP_SUBAGENTS` excludes native child files before they are read.

Gemini messages also retain stored thought summaries and tool activity when
ordinary text is empty. Each native message remains one normalized message;
tool names, call IDs and arguments are exposed through `invocations`.
Readable tool results are included in searchable content, while binary
result parts are omitted. Compact metadata does not duplicate the raw
thought, tool-call or result payloads.

Gemini token extraction reads the native per-message `tokens` fields in both
JSON and JSONL histories. The same six numeric fields survive metadata
compaction at 32 MiB. Cached tokens are separated from the prompt, tool-use
prompt tokens count as input, and generated thoughts count as output.
`thinking_tokens` describes the reasoning subset already included in output;
the aggregate counts it once. Invalid token fields are ignored, and messages
without usable API counts retain the existing estimation fallback.

Qwen Code reads current UUID-named JSONL sessions in
`projects/<project>/chats/`, including `chats/archive/`, alongside its legacy
`tmp/<project>/chats/session-*.json` histories. Native UUID fragments form one
message with the latest recorded usage, and parent links select the active
conversation branch. Thought text, tool calls and readable results, authored
user display text, and custom titles are preserved. Exact discovered files
and recognizable copied stores remain scoped to their supplied roots;
explicit scan roots exclude unrelated local stores. Configured Qwen paths
support the agent's tilde expansion and relative-path resolution.

Qwen also reads native subagent transcripts at
`projects/<project>/subagents/<parentSessionId>/agent-<agentId>.jsonl`.
Every record must agree on the parent session, agent and sidechain identity.
The external ID is an escaped JSON tuple of the original parent and agent IDs,
so filename sanitization cannot merge different agents. Completed rounds keep
their own usage once; separate tool-call records, bootstrap copies,
`.jsonl.stream` files and cumulative sidecar statistics add no API usage.
Optional `.meta.json` sidecars supply bounded descriptions, lineage and status
and participate in incremental selection. Reads are capped at 1 MiB, and a
missing or malformed optional sidecar does not discard the transcript.
The format follows the pinned [Qwen subagent writer](https://github.com/QwenLM/qwen-code/blob/a8990042e648a7807e251d99b3d37c0ee8c16100/packages/core/src/agents/agent-transcript.ts).

At 32 MiB, Qwen JSONL metadata retains reply identity, model, selected scalar
usage fields and tool-call counts without duplicating the raw content or
tool payloads. Its public token extractor keeps cached input separate and
uses the recorded total to distinguish additional Google reasoning tokens
from reasoning already included in OpenAI-compatible output. Ambiguous
reasoning stays in metadata; total-only records retain estimation instead
of receiving a guessed input/output split. Native transcript I/O failures
discard the incomplete conversation. Qwen streams completed conversations;
per-source completion hooks remain unsupported.

With `qwen-managed` (included in `all-connectors`), Qwen also reconstructs
Managed Session v1 journals in the same UUID-named chat locations. The reader
verifies contiguous event sequences, complete transaction coverage, canonical
event SHA-256 digests and the commit-marker hash chain before projecting any
history. Uncommitted events and a torn final row remain outside the committed
history. Message bodies come from the owning runtime's
`resources/<sessionId>/<kind>/<resourceId>` files, with recorded byte lengths,
SHA-256 verification, 64 MiB per-resource and 100 MiB cumulative read limits.
Chunked replies are reassembled as bytes before UTF-8 decoding. Reasoning,
tool activity, usage, native parent links and active-branch selection use the
same normalization as ordinary Qwen histories; committed manual or generated
titles take precedence over the first prompt.

Discovery includes the resources actually consulted, so a resource-only change
can refresh an old journal. Exact resource events select only their owning
session, including removal of an optional title. Excluding a required body
omits the whole conversation; in ordinary journals, an absent, invalid or
excluded optional title leaves the dialogue readable. Complete runtime and
home mirrors retain their resource ownership, while a copied transcript or project cannot borrow
neighboring transport resources. Source changes during projection or delivery
require a retry. The format follows the pinned
[Managed Session storage](https://github.com/QwenLM/qwen-code/blob/635a76be0bbd924ef41f606ed6e7fb63ee0af200/packages/core/src/managed-runtime/managed-session-storage.ts)
and [message projection](https://github.com/QwenLM/qwen-code/blob/635a76be0bbd924ef41f606ed6e7fb63ee0af200/packages/core/src/managed-runtime/managed-session-message-projection.ts).

Physically compacted `managed_session_snapshot_base_v1` journals are restored
from their content-addressed manifest and ordered resource pages. The reader
checks each page, the aggregate original bytes, the complete prefix's final
commit proof and the exact producer ownership/header bytes, then continues the
same commit chain through the newer physical tail. Pages are capped at 16 MiB
and the complete logical journal at 100 MiB. Every retained manifest resource
and each schema-declared dependency of a committed tail event must be present
and verified; this includes metadata that is optional in ordinary journals.
Opaque tool arguments, results and reply context do not create dependency
edges merely by containing reference-shaped JSON. Discovery and change checks
include the physical journal, manifest, pages and verified dependencies.
The conversation reports `managed_session.journal_storage` as
`snapshot_pages_v1` or `jsonl` while retaining the physical transcript's source
path. This follows the pinned
[snapshot reader](https://github.com/QwenLM/qwen-code/blob/635a76be0bbd924ef41f606ed6e7fb63ee0af200/packages/core/src/managed-runtime/local-managed-journal-snapshot.ts).

Canonical journal proofs and snapshot ownership checks use the producer's
ECMAScript number serialization, including fractional values, exponent notation,
negative zero and integers rounded to binary64. Free-form numeric payloads no
longer make a valid committed history unreadable. Typed sequence and timestamp
fields retain their safe-integer requirements, and every digest is still verified.
Without `qwen-managed`, Managed journals remain unsupported and ordinary native
and legacy histories continue to work with `connectors`.

Claude Code streaming scans continue to deliver healthy sources after a source
open/read failure, then return an error with the failure count and the first
original I/O error. A transcript that changes during reading is discarded.
A change during delivery withholds the completion receipt and requests a retry.
The collecting `scan()` API remains all-or-error, so its caller receives no
partial vector. Conversation-callback and completion-callback errors stop
traversal immediately, including when a source error was already deferred.

Claude Code remote mirrors accept exact transcripts and selected project,
session, and subagent directories, alongside CLI, XDG, Desktop and whole-home
copies. Original projects-relative identities and subagent parent links survive
transport renaming, and Desktop metadata-only sessions retain their source
roles. A qualified missing, malformed, foreign or symlinked selection stays
empty; it cannot scan unrelated histories in its transport container.
Overlapping selections share one discovered source and conversation while
retaining the owning source's provenance and workspace mappings.

Claude Desktop Code and Cowork history can also be discovered on Linux and
Windows. The connector reads `claude-code-sessions` and
`local-agent-mode-sessions` under the Desktop profile, including the Windows
MSIX package's local cache. A desktop record with a title and CLI session ID
can be indexed even after its transcript has expired. Its
`metadata.bodyAvailable` field records whether a message body was available.

Claude JSONL and JSON snapshots preserve readable thinking in content-block
order, including replies containing only thinking. Opaque signatures, redacted
thinking and image payloads stay out of searchable text. JSON snapshots also
retain tool results with their call IDs, error flags and timestamps. Flat and
wrapped replies preserve model, token usage and reply identity across the
existing metadata compaction threshold. Claude's injected context and compaction
summaries remain searchable as system messages. User-renamed sessions retain
their custom titles, followed in precedence by the generated title and the
first user prompt.

Factory accepts exact session JSONL files and neighboring `*.settings.json`
watch events, including settings deletion. Explicit roots stay scoped, and
overlapping sources retain the more specific owner's provenance and workspace
mapping. Settings-only changes refresh the conversation; excluded settings are
neither discovered nor read. A newly created settings file cannot be missed by
reusing a transcript-only resume receipt.

Factory and Kimi read each selected transcript together with its admitted
settings or state file as one checked snapshot. If a file disappears, changes,
or gains eligible metadata during the scan, that source requires a retry.
Healthy siblings still stream before the first original I/O error and failure
count are returned. Consumer cancellation stops immediately. Their boundary
APIs keep the streaming fallback so later metadata creation cannot be hidden
by a transcript-only completion receipt.

OpenHands V0 stores local sessions under `~/.openhands/sessions/<id>` and
server histories under `users/<user>/conversations/<id>` in the same store.
The connector also recognizes the `.openhands-state` mount. It reads
`events/<number>.json` in numeric order, takes the title from `metadata.json`
when available, and preserves user prompts, agent answers and tool results.
Numeric causes link results to their originating actions, including sessions
that predate model-issued tool call identifiers.

V0 tool-call responses preserve their recorded model and API prompt/completion
counters. Multiple actions can carry copies of the same model response; its
nonblank response ID authorizes one charge, while sibling actions retain their
content and invocations with `TokenDataSource::Suppressed`. Explicit prompt-cache
details are split out of the inclusive prompt count, preserving reported totals.
An unusable cache breakdown preserves the inclusive counters and records its
status. Native finish, thinking and condensation-request actions with no visible
text can retain a valid charge as an empty record marked `extra.cass.usage_only`.
Missing IDs, malformed primary counters and conflicting copies retain explicit
usage status instead of asserting an API total. Session-wide `llm_metrics` are
cumulative across agent and condenser calls and are not charged per action;
ordinary answers without a persisted response envelope retain estimation.

The V0 CLI can also write the full trajectory to a JSON file using
`save_trajectory_path`. Select that file directly to import it. The reader
validates the entire event array and identifies OpenHands from its versioned
system action or native tool-call metadata. The exported array carries no
conversation ID, so the file supplies its source identity.

OpenHands accepts conversation directories, `events` directories, individual
event files, and `base_state.json` (SDK) or `metadata.json` (V0) watch events. New events, metadata updates,
directory membership changes, and targeted deletion events refresh the complete
owning conversation. Each scan selects its event list once before parsing.
Selected event I/O failures discard the incomplete conversation; healthy
conversations continue streaming before the scan reports the original error.
Callback errors stop immediately. Excluding an event or reconstruction metadata
skips the entire conversation in both discovery and scanning.

Qualified OpenHands mirrors resolve copied application stores, conversation
subtrees, event directories, exact event fragments and whole homes. Each remote
selection admits only its own event files and metadata; event-only copies
cannot borrow a neighboring `base_state.json`. Multiple selected fragments
reconstruct one conversation in numeric event order, preserving the original
remote conversation identity and the most specific source's provenance and
workspace rewrite. Physical directory aliases and overlapping selections do
not duplicate messages. Missing, foreign, malformed or symlinked selections
do not import unrelated histories from their transport directory.

OpenHands SDK reconstruction follows the saved `leaf_event_id`, parent links, and
deliberately empty heads. Rewinds and alternate roots no longer merge abandoned
branches into the visible conversation. Damaged native event files retain their
filename-derived ancestry; duplicate IDs or cyclic active ancestry request a
retry. Metadata reports the active leaf and the count of readable archived
events. The selected event files and optional state file are checked before and
after reconstruction and delivery, so a changed head or newly appended event
cannot silently certify an inconsistent conversation.

SDK `MessageEditEvent` records replace the targeted agent answer on the active
branch. Final `FinishAction.message` text survives alongside its reasoning and
tool invocation. Injected `extended_content` remains visible as system context,
separate from authored user text. ACP tool events keep the last streamed update
per call within each message-delimited segment, with one invocation and a
separate tool result. Structured arguments, status, errors, diffs, terminal
references, and explicit empty/false/zero outputs are retained; encoded media is
represented by a readable placeholder in transcript content.

Grok accepts exact `updates.jsonl`, `chat_history.jsonl`, and `summary.json`
events for one session, and group `.cwd` events for that group's immediate
sessions. Deletion events refresh the surviving history. Discovery and parsing
use the same admitted file set; excluded fallback transcripts and metadata are
never reopened by the parser. Incremental scans consider existing admitted
files only, so absent optional files do not cause repeated unchanged scans.
Qualified mirrors keep workspace metadata inside their copied scope. Selected
transcript I/O failures discard the incomplete session, stream healthy
sessions, then return the original error with a failure count. Callback errors
stop immediately. Grok uses the conservative streaming boundary fallback
because optional source files can appear after indexing.

With `grok-sqlite` (included in `all-connectors`), Grok also reads the unified
Build's local `agent-host/sessions/<uuid>/{meta.json,session.sqlite}` stores
described in [#38](https://github.com/Dicklesworthstone/franken_agent_detection/issues/38).
The reader follows the manifest and its SHA-256-verified message blobs in one
read transaction. It preserves authored queries, assistant replies and
reasoning, structured tool and skill calls, linked tool outputs, native session
IDs, titles, workspaces and timestamps. Agent instructions and environment
snapshots are omitted. Standalone generated notices remain system context;
plain authored prompts retain their user role. The selected model belongs to
conversation metadata, without attributing it to every historical message.
Explicit per-message model/provider identities remain attached to their own
turns. Tool results retain ordinary JSON arrays, wrapper objects and scalar
values while excluding nested media payloads; native rich-content arrays
remain readable text.

Native user and assistant image/file parts also remain searchable as bounded
attachment placeholders in their original part order. Their MIME type and
filename, when valid, appear with the original part index in
`extra.cass.attachments`; encoded bytes and media URLs are not retained.
Authored text supplies the fallback title ahead of an attachment placeholder.

The native transcript is the active model-context list. Compaction can remove
earlier turns from that list, so conversations report `history_kind=model_context`
and `history_complete=false`. Native and legacy stores can be scanned together.
Local home, agent-host, sessions, session-directory and exact database, metadata
or SQLite sidecar selections retain their scope, including bare relative names
after a watched sidecar is deleted. Database, WAL, rollback-journal and metadata
changes refresh the conversation; an exact file event also refreshes old data.
Excluding the database, metadata, WAL, SHM or rollback journal skips the native
session before parsing. Remote SQLite copies remain unread. Missing or corrupt
message blobs, malformed message references, unsupported metadata and retained
sessions with missing or invalid databases require a retry after healthy
sessions stream. The database, WAL, rollback journal and metadata are observed
from selection through delivery; replacement, mutation, disappearance or a
newly appearing WAL/journal also requires retry. Unreadable native
stores and session-selection failures likewise preserve healthy delivery,
then report the first source error and total failure count. Collecting scans
and discovery never return a successful partial result. Native scans use the
same conservative boundary fallback without completion receipts.

ChatGPT accepts exact `.json` and `.data` files inside native
`conversations-*` directories as scan roots, retaining the owning directory's
plaintext or encrypted storage version. Overlapping app, profile and exact-file
roots select each canonical source once; the most specific root supplies its
discovery provenance. Missing native sources stay scoped, and exclusions apply
before source hooks or parsing. Completion receipts follow successful delivery
and are suppressed if the file changed during the scan. Plain and encrypted
files enforce the 100 MiB limit during the read, before decryption.

An explicitly selected `conversations.json` file or numbered shard such as
`conversations-000.json` imports a plaintext ChatGPT export array. For split
exports, select individual shards or the extracted account export directory containing
`index.html` or `chat.html`. Directory scans read only the conversation JSON files
at that level. Discovery, freshness checks and completion receipts apply to each
shard independently, including when reading a mirrored export. Native files within `conversations-*` retain their storage-version
rules, even when named `conversations.json`.

```rust
use franken_agent_detection::{ChatGptConnector, Connector, ScanContext, ScanRoot};
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(PathBuf::from("/archive/conversations.json"))],
        None,
    );
    ChatGptConnector::new().scan_with_callback(&ctx, &mut |conversation| {
        println!("{:?}: {} messages", conversation.title, conversation.messages.len());
        Ok(())
    })
}
```

With `chatgpt` or `chatgpt-zip` enabled, you can also select the downloaded ZIP
itself as an exact local or mirrored file. The importer recognizes a root export
viewer and conversation JSON files, validates every shard before delivery, and
records one completion for the entire archive. Each conversation records its
member filename in `metadata.export_member`. Attachments and account files stay
unopened. The export size limit applies separately to each decompressed conversation shard.

Mapping-based ChatGPT histories preserve regenerated replies. Each searchable
message carries its mapping identity in `extra.cass.node_id` and its parent in
`extra.cass.parent_node_id` when supplied. A valid `current_node` chain sets
`extra.cass.on_active_branch` for every emitted message, including false for
alternate replies. Missing or broken chains leave membership unspecified. Parents
precede descendants in acyclic histories even when timestamps are missing or out
of order.

Exports use the same message, voice-transcript and tool normalization as native
history. Provider conversation IDs are retained; missing IDs get deterministic,
source-qualified fallbacks. The default size limit is 100 MiB per loose file or decompressed ZIP shard.
For larger account exports, set `CASS_CHATGPT_EXPORT_MAX_BYTES` to a positive byte count
(for example, `1073741824` for 1 GiB). Files and shards above 100 MiB are streamed
one conversation at a time, with a 100 MiB limit per conversation. The importer validates
the complete file or all selected ZIP shards before delivering the first conversation. One completion receipt covers
the whole unchanged export after all callbacks succeed; valid empty exports
complete with zero conversations. Malformed exports and callback failures return
an error without a completion receipt.

OpenClaw SQLite discovery includes each native database, its existing required
WAL, and any optional SHM file. A WAL-only update refreshes the complete native
history, and excluding either sidecar skips the whole database before opening
it. Exact database and WAL events stay scoped, including removed WAL events.
Missing selected native files cannot fall back to unrelated live stores.
Unchanged native stores still establish ownership before incremental filtering,
so a freshly copied legacy transcript cannot replace authoritative SQLite
history merely because its filesystem timestamp is newer.

OpenClaw also reads retained `*.jsonl.reset.<timestamp>[.<generation>]` and
`*.jsonl.deleted.<timestamp>[.<generation>]` histories. Plain archives work with
`connectors`; enable `openclaw-zstd` to read their optional `.zst` encoding
without a SQLite dependency. `openclaw-sqlite` enables that decoder too.
Each archive generation keeps a distinct stable identity across compression,
with the original session ID, reason and timestamp preserved as metadata.
A native SQLite session with the same ID does not erase older generations.
Plain and compressed copies of one generation are deduplicated. Runtime
trajectories, compaction checkpoints, backups and staging files are excluded.

Plain archives can exceed 100 MiB in aggregate. Compressed archives follow the
producer's 4 GiB decoded-byte limit, while each JSONL record remains limited
to 100 MiB. Reads are bounded to the opened file's length, retain the decoder's
128 MiB window limit, and report progress during long reads. The normalized
conversation still occupies memory proportional to its retained history.

Archive timestamps refresh renamed histories whose file modification times
remain old, and exact transcript-file events refresh their selected history.
Archive reads enforce raw and decoded byte budgets and check the source before
reading, before delivery and before completion. Source changes or incomplete
compressed frames produce a retry error after healthy histories stream;
consumer cancellation stops immediately.

Hermes incremental scans use database and WAL freshness, then deliver one
complete session at a time from a single read transaction. Invalid metadata
or transcript rows fail only the affected session; healthy sibling sessions
and other profiles still stream before the scan returns the source error.
Consumer callback errors stop immediately. New activity in an open session is
no longer hidden by its original start time, and corrections to old sessions
are included even when their saved activity timestamps do not change. Exact WAL
events resolve only their owning database; explicit roots do not import an
unrelated context data directory. Database/sidecar exclusions apply to the
whole source. Hermes uses the streaming boundary fallback because a later WAL
cannot be certified by an earlier database-only completion receipt.

OpenClaw and Hermes continue streaming healthy histories before returning a
native-store read error. Unsupported schemas remain skippable; corrupt stores
and stores that disappear during traversal are reported to the caller.
Errors returned by the conversation callback still stop scanning immediately.

Goose selects native database/WAL changes and replays complete sessions from
one read transaction, emitting each session without retaining the normalized
database corpus. Unchanged native databases still establish ownership when
selected legacy JSONL files must be reconciled within the same store.
Ownership and legacy deduplication are scoped by source origin and canonical
store directory, so equal session IDs in different profiles or remote sources
stay independent. Native and legacy conversations retain their origin metadata.
Exact database, WAL and JSONL roots remain scoped, including missing file
events. Database/sidecar exclusions apply to the whole source. Read failures
are returned after healthy delivery, callback errors stop immediately, and
the boundary API uses the streaming fallback instead of incomplete receipts.

Passing a JSON file from `goose session export --format json` as a scan root
imports that session under its original ID, even after the file is renamed.
The importer preserves the exported message order, title and working directory.
An explicitly selected native database owns matching exports in the same
directory and origin. Goose identifies delegated sessions with `is_sidechain`,
preserves recorded parent IDs, and honors `CASS_SKIP_SUBAGENTS` for both
SQLite and exported sessions.

Goose native messages retain readable thinking and tool-response text, including
tagged errors and embedded text resources. Response-only rows use the tool role
and retain call IDs without creating extra invocations. Native SQLite sequence
IDs and JSONL append order resolve timestamp ties. Per-message inference
metadata supplies the resolved model and provider, and assistant usage records
remain available even when no readable text was returned. Cache reads and
writes are subsets of Goose's input-token total; extraction separates those
buckets before summing, and never repeats session totals on every message.

Crush also selects complete histories by database and WAL freshness. Edits to
old replies, session titles and usage counters refresh the conversation even
when message timestamps stay unchanged. Discovery includes required WALs and
optional SHM files, and excluding either sidecar excludes the whole source.
Exact database and WAL events retain their selected scope and provenance;
overlapping roots read each physical database once. Reads use one transaction,
report database failures after healthy histories, and honor callback errors
immediately. Crush uses the streaming boundary fallback because a later WAL
cannot be covered by an earlier database-only receipt.

Crush reads the native typed `data` envelopes as well as historical flat parts.
Authored text, readable reasoning, tool-only turns and tool results survive
normalization; result metadata preserves call IDs and error status without
counting another invocation. Native Unix-second timestamps become milliseconds,
while existing millisecond exports remain compatible. Hidden model context,
reasoning signatures and encoded media are omitted. Tool arguments are retained
up to 64 KiB, and session usage totals remain conversation metadata.

Crush keeps histories in distinct databases independent even when their native
session IDs match, and each conversation retains its selected source origin.
Directory and file aliases still share one physical source, with exact database
or WAL selections taking precedence over broader roots. One read transaction
inventories session IDs and reconstructs each history before loading the next.
Consumer cancellation stops those reads immediately; a later unreadable session
still allows earlier healthy delivery and subsequent healthy stores before the
scan reports the source failure.

### Bounded JSONL imports with coverage

The `transcript` module provides a separate import boundary for caller-supplied
readers and exact file selections. It emits inert JSON objects with caller-owned
source, principal, revision, provider version and workspace attribution, stable
record keys, byte spans and physical line/order information. It performs no
home-directory discovery, indexing or transcript-directed actions.

```rust
use franken_agent_detection::transcript::{
    collect_jsonl, TranscriptIdentity, TranscriptOptions, TranscriptSource,
    TranscriptStatus,
};

let source = TranscriptSource {
    identity: TranscriptIdentity {
        source_id: "selected-archive".into(),
        principal_id: "import-owner".into(),
        revision: "immutable-snapshot-1".into(),
        provider: "my-harness".into(),
        provider_version: "1".into(),
    },
    workspace: Some("/work/project".into()),
};
let bytes = b"{\"role\":\"user\",\"content\":\"saved prompt\"}\n{\"unfinished\":";
let imported = collect_jsonl(&bytes[..], &source, TranscriptOptions::default(), None)?;
assert_eq!(imported.records.len(), 1);
assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
assert_eq!(imported.gaps.len(), 1);
# Ok::<(), anyhow::Error>(())
```

`stream_jsonl` yields records, gaps and a final outcome without collecting the
source. `stream_jsonl_files` reads only the selected regular files and continues
healthy files after a source failure. It checks opened-file and path revisions
around delivery, so observed replacement or mutation yields `Changed`, not a
successful completion. Consumer errors stop immediately. Limits cover selected
source count, source bytes, physical record bytes, line count and emitted records;
oversized records are refused before allocation or draining their tails.

Gaps distinguish malformed JSON, invalid UTF-8, truncated tails, recovery limits,
schema refusals, I/O failures and read limits. Bounded suffix recovery retains
complete known envelopes with exact spans while still reporting discarded bytes.
An optional stateful validator can reject unknown records or provider versions.
By default, an unterminated final record is a gap; producers that commit complete
JSON without a final newline can opt in to that policy.

All records carry `ObserveOnly`. The caller must bind each revision to immutable
input bytes, use the record keys for idempotent replay, and commit a source only
after the import function returns successfully. A terminal callback is still part
of delivery: changing a selected file or discovered directory inside that callback
rejects the returned receipt without emitting a second terminal event or proceeding
to later siblings. This also applies to native normalization and file-page cursors.
Previously reported `Changed` and `Unavailable` outcomes still allow healthy sibling
sources to continue. Without a schema validator, `Complete` means
complete JSON-object framing. Provider-specific normalization and per-message
span mapping remain the connectors' separate responsibility; this API does not
claim complete normalized provenance for every native format.

### Bounded directory discovery

`transcript::discovery` discovers transcripts beneath explicit caller-selected
directories. It applies independent per-root entry, file and depth budgets,
reports each root's gaps and outcome, and keeps healthy selected roots available
when another root is missing or unreadable. It never adds home directories or
follows paths found in transcript text.

```rust
use franken_agent_detection::transcript::{
    collect_discovered_jsonl_files, TranscriptIdentity, TranscriptOptions,
    TranscriptSource,
    discovery::{
        collect_transcript_directories, SelectedTranscriptDirectory,
        TranscriptDiscoveryOptions,
    },
};

let selection = SelectedTranscriptDirectory {
    path: "/archives/selected-project".into(),
    source: TranscriptSource {
        identity: TranscriptIdentity {
            source_id: "project-archive".into(),
            principal_id: "import-owner".into(),
            revision: "immutable-snapshot-1".into(),
            provider: "claude_code".into(),
            provider_version: "producer-version-from-my-archive".into(),
        },
        workspace: Some("/work/project".into()),
    },
};
let discovery = collect_transcript_directories(
    &[selection], TranscriptDiscoveryOptions::default(),
)?;
let options = TranscriptOptions::default();
for batch in discovery.files.chunks(options.limits.max_sources) {
    let imports = collect_discovered_jsonl_files(batch, options, None)?;
    // Retain each import's records, gaps and outcome, together with the
    // discovery gaps/outcomes, before claiming complete archive coverage.
    for imported in imports {
        println!("{:?}: {} records", imported.outcome.status, imported.records.len());
    }
}
# Ok::<(), anyhow::Error>(())
```

The default scope selects `.jsonl` files, with at most 64 roots, 100,000 entries
and 1,024 files per root, and 32 nested directory levels. Extension matching is
case-sensitive; an empty extension list selects every regular file. All directory
entries count toward the entry budget, including filtered names and links. A
directory is fully enumerated before its entries are sorted and delivered; if
that enumeration exceeds its remaining budget, no arbitrary filesystem-order
prefix is emitted. A file limit, depth limit, skipped link or read failure is an
explicit gap. Only a fully observed selected scope can report `Complete`.

Files are ordered deterministically within each root. Their source IDs combine
the caller's root ID with the losslessly encoded relative path; same-named files
in separate roots or principals remain distinct, including non-UTF-8 names.
Moving an unchanged archive to another transport directory does not change those
keys. The caller still owns the immutable revision-to-bytes binding.

Discovered files retain private filesystem observations and a shared open root
handle. `stream_discovered_jsonl_files` and `collect_discovered_jsonl_files` reopen
descendants relative to directory handles, refusing symlinks at every component,
and verify root, ancestor and file observations before reading and around record
delivery. Replacing a file between discovery and import yields `Changed` before
new content is delivered under the old observation. An observed mutation during
delivery suppresses a successful completion. Consumer errors stop immediately.

The explicit root's final component must be a directory, including when spelled
with trailing separators. Ancestor aliases in the caller's root path are allowed
and resolved at admission. Discovered selections are in-memory handles, not
durable cursors. Metadata checks detect observed changes; they do not freeze a
multi-file snapshot or replace immutable revision ownership. Keep discovery
coverage separately from file coverage: importing every discovered file cannot
fill a gap where directory enumeration was limited.

### Native normalized imports

`transcript::normalized` connects the bounded import reader to native message
projectors. Select the wire format with `NativeTranscriptFormat`:

| Profile | Source provider | Input | Completion requirements |
| --- | --- | --- | --- |
| `ClaudeCodeProject` (default) | `claude_code` | Claude project JSONL | Complete coverage of the selected snapshot |
| `ClaudeCodeStream` | `claude_code` | Claude SDK stream-json capture | Matching terminal results for initialized sessions |
| `CodexExec` | `codex` | Captured `codex exec --json` stdout | Terminal turns and completed non-plan items |
| `CodexRollout` | `codex` | Native Codex rollout JSONL | Canonical history reconstructed at actual snapshot EOF |
| `PiAgent` | `pi_agent` | Pi native session JSONL | Archive tree reconstructed at actual snapshot EOF |
| `OhMyPi` | `omp` | Oh My Pi native session JSONL | Archive tree reconstructed at actual snapshot EOF |

For native project logs and archives, a complete snapshot does not mean the
agent's live session has ended.

```rust
use franken_agent_detection::transcript::{
    TranscriptIdentity, TranscriptSource, TranscriptStatus,
    normalized::{collect_normalized_jsonl, NormalizedImportOptions},
};

let source = TranscriptSource {
    identity: TranscriptIdentity {
        source_id: "selected-claude-archive".into(),
        principal_id: "import-owner".into(),
        revision: "immutable-snapshot-1".into(),
        provider: "claude_code".into(),
        provider_version: "producer-version-from-my-archive".into(),
    },
    workspace: Some("/work/project".into()),
};
let bytes = br#"{"type":"user","sessionId":"session-a","message":{"role":"user","content":"Review this change"}}
"#;
let normalized = collect_normalized_jsonl(
    &bytes[..], &source, NormalizedImportOptions::default(),
)?;
assert_eq!(normalized.outcome.status, TranscriptStatus::Complete);
let imported = normalized.into_conversations("selected-archive.jsonl");
assert_eq!(imported.conversations.len(), 1);
assert_eq!(imported.conversations[0].conversation.messages[0].role, "user");
# Ok::<(), anyhow::Error>(())
```

#### Codex exec captures

For captures produced by `codex exec --json`, set the source provider to
`codex` and select the exec profile explicitly:

```rust
use franken_agent_detection::transcript::normalized::{
    NativeTranscriptFormat, NormalizedImportOptions,
};

let options = NormalizedImportOptions {
    format: NativeTranscriptFormat::CodexExec,
    ..NormalizedImportOptions::default()
};
```

Codex text, reasoning, commands, file changes, MCP calls, web searches, delegated
tool activity and plans use the existing native item projector. Completed items
keep their completion-record order, byte spans and replay keys. The stdout
format does not contain the original user prompt, so the importer does not
reconstruct one.

Started and updated items remain observations while their latest unfinished
snapshot is retained within explicit native-state bounds. Useful plan, text,
reasoning and tool-call progress survives a turn boundary, interrupted boundary,
EOF or partial read failure. Deferred messages retain the original snapshot's
record identity, byte span, physical line and ordinal. They carry
`extra.cass.exec_snapshot_complete = false`; running tools do not acquire
fabricated result messages. An accepted completion, including an empty one,
discards provisional state. Empty replacement snapshots clear earlier content.

Terminal turns finalize todo-list snapshots even when the producer never emits
`item.completed` for the plan. Other unfinished items retain `IncompleteCapture`,
and fatal errors and failed turns retain `CaptureFailed`. Concatenated threads
keep their native session identities. Duplicate or inconsistent item identities,
malformed fields and unsupported content remain explicit gaps; readable supported
parts can still survive a partial record.

`max_native_items` defaults to 16,384 tracked item identities per turn, including
completed IDs needed for replay detection. `max_native_bytes` defaults to 16 MiB
of retained snapshot source bytes. Replacements and accepted completions release
the previous byte charge. Either native-state bound reports `ItemLimit` and stops
the source. Completed records have message-budget priority over deferred snapshots;
each deferred group's original-record fan-out and remaining source budget are
checked before its expanded output is allocated.

Codex terminal token reports are cumulative thread observations at
`metadata.thread_token_usage`; they are not added to individual messages as
per-call API usage. Plain file imports check source revisions around deferred
delivery, and discovered imports retain their directory capabilities through
terminal and EOF callbacks. Consumer cancellation stops further messages, source
outcomes and later selected files immediately.

#### Native Codex rollout snapshots

For a selected native Codex rollout, use `CodexRollout` with source provider
`codex`. This profile shares the Codex connector's history reducer, including
modern envelopes and historical header-plus-Responses JSONL records.

```rust
use franken_agent_detection::transcript::{
    TranscriptIdentity, TranscriptSource, TranscriptStatus,
    normalized::{collect_normalized_jsonl, NativeTranscriptFormat, NormalizedImportOptions},
};

let source = TranscriptSource {
    identity: TranscriptIdentity {
        source_id: "selected-codex-rollout".into(),
        principal_id: "archive-owner".into(),
        revision: "immutable-snapshot-1".into(),
        provider: "codex".into(),
        provider_version: "producer-version-from-my-archive".into(),
    },
    workspace: Some("/work/project".into()),
};
let options = NormalizedImportOptions {
    format: NativeTranscriptFormat::CodexRollout,
    ..NormalizedImportOptions::default()
};
let bytes = br#"{"type":"session_meta","payload":{"id":"thread-a","model_provider":"openai"}}
{"type":"turn_context","payload":{"turn_id":"turn-a","model":"saved-model"}}
{"type":"response_item","payload":{"type":"message","id":"answer-a","role":"assistant","content":"The build passed."}}
{"type":"token_usage_record","payload":{"thread_id":"thread-a","turn_id":"turn-a","response_id":"response-a","usage":{"input_tokens":12,"output_tokens":3}}}
"#;
let imported = collect_normalized_jsonl(&bytes[..], &source, options)?;
assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
assert_eq!(imported.messages.len(), 1);
assert!(!imported.messages[0].supporting_records.is_empty());
# Ok::<(), anyhow::Error>(())
```

Canonical `Message` events wait until actual source EOF. Later rows can revise
response usage, reconcile duplicate prompt or answer representations, enrich tool
results, or change rollback membership. The shared reducer applies those changes
before delivery, retaining archived rolled-back messages and their accounting.
An otherwise complete archive may end with an open turn or only a session header;
it does not need a stdout-style terminal-turn record.

Each delivered message keeps its primary record ID and exact source location.
`ImportedMessage.supporting_records` identifies additional context, reconciliation,
usage-revision and rollback records used to reconstruct it. These keys are sorted
by source position, unique, and exclude the primary record. Conversation conversion
preserves them in `extra.cass.import.supporting_records`.

For this profile, `max_native_items` (16,384 by default) and `max_native_bytes`
(16 MiB) bound retained source records and bytes across the entire snapshot.
`max_provenance_links` defaults to 131,072 supporting-source links during history
reconstruction. Exhausting these bounds yields `Limited` with `ItemLimit` or
`ProvenanceLimit`, without publishing a tentative canonical history or issuing a
continuation. A read failure before EOF also leaves that private history
undelivered. Source-wide and per-record message budgets still apply to final
output. Unknown or malformed native data remains visible through explicit gaps.

#### Native Pi and OMP archives

Select `PiAgent` with source provider `pi_agent`, or `OhMyPi` with provider `omp`,
for one caller-selected native JSONL session snapshot. These profiles share the
Pi/OMP scanners' tree and message parser. Session header versions 1 through 3 are
supported, along with older headers that omit the version.

Canonical messages and control observations wait for actual snapshot EOF.
Forward parent references, later model changes, saved leaf selection, compaction,
context edits and labels can affect earlier entries. A page boundary retains the
private reconstruction in its cursor; it never publishes an interim tree. A
read failure or hard framing/native-state limit before EOF leaves that history
undelivered. Header-only archives are valid. Readable archives without a session
header use a source-local session and report `IncompleteCapture`.

Every archived branch remains available in source order. Each message's
`extra.cass.on_active_branch` and `extra.cass.in_active_context` describe the
reconstructed selection and context; model and provider attribution follow that
entry's own ancestry. An empty Pi saved `leafId`, or an OMP null `activeLeafId`,
selects an empty active context without removing archived messages. Native tool
calls/results, summaries, custom messages and bounded media descriptors use the
same projection as scanning. Standalone `usage`/`model_usage` and empty billed
assistant replies retain their own reported counters, including zero usage.

Messages keep the exact primary record ID, byte span, physical line and original
parsed-record ordinal. `ImportedMessage.supporting_records` identifies additional
header, branch selection, parent, model, compaction, context-edit, label and saved
workspace records used in reconstruction. Source positions distinguish repeated
content and recovered records on the same physical line; native entry IDs do not
replace those replay keys. Conversation conversion preserves the supporting keys.

The same `max_native_items`, `max_native_bytes` and `max_provenance_links` bounds
used by native Codex rollouts apply across the entire Pi/OMP snapshot, including
resumed pages. Source-wide and per-record message budgets still govern final
delivery. Diagnostics are bounded and do not copy rejected payloads. Conflicting
session headers, future versions and unknown or damaged structural controls
withhold canonical reconstruction and report explicit gaps. Readable partial
content remains usable with gaps. Malformed `model_usage` rows that the shared
parser discards cannot redirect the tree or discard unrelated readable turns.

Damaged parent links report a gap alongside the native parser's linear fallback.
Invalid saved workspace bindings also remain explicit gaps. Native `cwd` and
workdir controls are observations: the caller-selected workspace stays
authoritative, and imported content retains `ObserveOnly` authority.

These profiles read native session JSONL only. SQLite containers, Pi's
`native_v2` Session Store V2 sidecars, Pi durable-harness commit logs and Bonsai
v4 transaction archives require their separate format handlers; selecting
`PiAgent` or `OhMyPi` does not enable those storage formats.

#### Shared provenance and delivery

The streaming API emits `Message`, `Observation`, `Gap` and `End` events. Messages
contain the normal `NormalizedMessage`, including tool invocations, tool-result
links, sanitized media/server results, and usage-only replies. Recognized control
records and SDK run summaries remain separate observations, so aggregate run
usage is not counted again as another assistant call. Unknown envelopes,
unsupported content and malformed native fields produce normalization gaps;
known readable parts of the same record can still survive. A complete JSON frame
alone never certifies complete normalization.

Every message has a typed replay ID containing its original record key, native
format profile, normalizer version and projection index. A user envelope can
yield several tool results plus a prompt; those messages share the exact original
byte span but have distinct projection indices. Session keys include the entire
caller identity and native format, so equal native IDs, titles or timestamps in
different sources or principals do not merge. Missing native session IDs use an
explicit source-local session. SDK child ownership remains in message metadata.

Caller workspace attribution and `ObserveOnly` authority are stored outside
native metadata. Native paths and tool arguments do not cause file reads or
actions. `provider_version` preserves the caller's product/version label;
`NORMALIZER_VERSION` independently versions the supported projection contract.
The caller must still bind the source revision to immutable input bytes.

`NormalizedImportOptions` adds source-wide and per-record message budgets and a
session-count budget to the framing limits. A record's message fan-out is admitted
together; refused output is not delivered, and a hard limit ends the source with
`Limited`. Native-state and provenance limits also remain explicit coverage gaps.
`stream_normalized_jsonl_files` and `collect_normalized_jsonl_files` read only the
exact selected files, preserve replacement/mutation checks, and retain outcomes
for unreadable sources while continuing healthy siblings. A consumer error stops
immediately without a successful source outcome or later sibling delivery.

For directory-discovered archives, select the native profile and use
`stream_discovered_normalized_jsonl_files` or
`collect_discovered_normalized_jsonl_files` with the saved discovered selections.
They retain the directory capabilities and original filesystem observations all
the way through native message projection. A stale file produces a changed-source
outcome before projection, and each file gets independent native session state,
message budgets, gaps and coverage. The selected profile's completion rules also
apply to discovered sources. Import batches must fit
`options.transcript.limits.max_sources`; keep the directory discovery outcomes
alongside the normalized results. Successful file normalization does not fill a
missing or limited discovery scope.

`into_conversations` groups the collected messages into the existing
`NormalizedConversation` model in first-seen session order. It keeps authoritative
per-message provenance in `extra.cass.import` and source coverage in
`metadata.import.source_coverage`. Its `source_path` argument is a caller-provided
location label and is never opened. Conversation `external_id` values are also
source-qualified; the original native session ID stays in the typed identity and
metadata. Partial coverage remains visible even when
all messages are rejected and no conversation is produced.

Other provider formats, including Prime's branch-aware histories, still need
their own native projection before they can emit normalized completion outcomes.

#### Mixed native import batches

`stream_normalized_jsonl_batch` and `collect_normalized_jsonl_batch` accept an
ordered manifest with an explicit native profile for each source. Use
`NativeTranscriptSelection::selected(&file, format)` for an exact
`SelectedTranscriptFile`, or `::discovered(&file, format)` for an existing
`DiscoveredTranscriptFile`. Both kinds can appear together, across all six
profiles. Discovered entries retain their original directory capabilities and
filesystem observations. The `source()` and `format()` getters expose each
entry's selected identity and profile.

For example, import a selected Claude project log and Pi archive together:

```rust
use franken_agent_detection::transcript::{
    SelectedTranscriptFile, TranscriptIdentity, TranscriptSource,
    normalized::{
        NativeTranscriptFormat, NativeTranscriptSelection, NormalizedBatchOptions,
        collect_normalized_jsonl_batch,
    },
};

let selected = |path: &str, provider: &str| SelectedTranscriptFile {
    path: path.into(),
    source: TranscriptSource {
        identity: TranscriptIdentity {
            source_id: path.into(),
            principal_id: "archive-owner".into(),
            revision: "sealed-copy-1".into(),
            provider: provider.into(),
            provider_version: "unknown".into(),
        },
        workspace: Some("/work/project".into()),
    },
};
let claude = selected("/archives/claude/session.jsonl", "claude_code");
let pi = selected("/archives/pi/session.jsonl", "pi_agent");
let manifest = [
    NativeTranscriptSelection::selected(&claude, NativeTranscriptFormat::ClaudeCodeProject),
    NativeTranscriptSelection::selected(&pi, NativeTranscriptFormat::PiAgent),
];
let imports = collect_normalized_jsonl_batch(&manifest, NormalizedBatchOptions::default())?;
assert_eq!(imports.len(), 2); // Every selected source retains its own outcome.
# Ok::<(), anyhow::Error>(())
```

`NormalizedBatchOptions` contains the shared `NormalizedImportOptions` settings
without a batch-wide format. It supports `Default` and conversion from existing
import options. `transcript.limits.max_sources` bounds the entire manifest; every
other limit applies independently to each source. The complete manifest,
provider/profile pairings and duplicate identities are validated before any file
is opened or event is delivered. Empty manifests do not discover inputs.

Each source starts with fresh native state and budgets, preserving its selected
principal, revision, workspace and native completion rules. Results follow
manifest order, including sources with no messages. Unreadable, changed, partial
or limited sources keep explicit outcomes while healthy later entries continue.
Consumer cancellation or mutation during a terminal callback returns an error
and stops later delivery; persist streamed events only after successful return.
The manifest operates over independently checked source snapshots, with discovery
coverage retained separately. Existing homogeneous file and discovered-file APIs
use the same engine and preserve their signatures and behavior.

### Resumable immutable imports

`transcript::normalized::stream_normalized_jsonl_page` normalizes one physical-line
page from an immutable `Read + Seek` snapshot.
`stream_normalized_jsonl_file_page` provides the same contract for one exact
selected file, including native filesystem revision checks. Both return a
`NormalizedTranscriptPage` with cumulative coverage and an optional serializable
`NormalizedTranscriptCursor`. They support all native profiles above and
resume from the saved byte boundary without rereading the accepted prefix.

```rust
use std::io::Cursor;
use franken_agent_detection::transcript::{
    TranscriptIdentity, TranscriptSource, TranscriptStatus,
    normalized::{NormalizedPageOptions, stream_normalized_jsonl_page},
};

let source = TranscriptSource {
    identity: TranscriptIdentity {
        provider: "claude_code".into(),
        principal_id: "selected-account".into(),
        source_id: "selected-archive".into(),
        revision: "immutable-snapshot-1".into(),
        provider_version: "unknown".into(),
    },
    workspace: None,
};
let bytes = concat!(
    r#"{"type":"user","message":{"role":"user","content":"Hello"}}"#, "\n",
    r#"{"type":"assistant","message":{"role":"assistant","content":"Hi"}}"#, "\n",
);
let mut reader = Cursor::new(bytes.as_bytes());
let options = NormalizedPageOptions { lines_per_page: 1, ..Default::default() };
let first = stream_normalized_jsonl_page(
    &mut reader, &source, options, None, &mut |_| Ok(()),
)?;
let saved = serde_json::to_vec(first.continuation.as_ref().unwrap())?;
let cursor = serde_json::from_slice(&saved)?;
let last = stream_normalized_jsonl_page(
    &mut reader, &source, options, Some(&cursor), &mut |_| Ok(()),
)?;
assert_eq!(last.outcome.status, TranscriptStatus::Complete);
assert_eq!(last.outcome.messages_emitted, 2);
assert!(last.continuation.is_none());
# Ok::<(), anyhow::Error>(())
```

Native cursors preserve per-session message indices, Claude SDK initialization,
model and result-deduplication state, Codex exec item identities and unfinished
snapshots, and the bounded records retained for native Codex rollout reconstruction.
Page boundaries do not finalize incomplete captures or flush pending state.
Final EOF output retains the same ordered messages, observations, gaps, primary
and supporting record provenance, and replay keys as a one-shot import. Framing,
message, session, native-item, retained-byte and provenance-link budgets apply
across the whole source.

For `CodexRollout`, `PiAgent` and `OhMyPi`, nonfinal pages have no canonical
messages; their continuation retains the staged records until actual EOF. The
physical-line page budget bounds new input read by each call. The final page can
deliver the bounded snapshot's entire reconstructed message history, including
messages whose source rows were read on earlier pages. These APIs require
immutable selected snapshots; import a new revision when the underlying archive
changes.

Commit accepted events and their cursor together only after the page call returns
successfully. Consumer cancellation returns no new cursor and leaves the supplied
checkpoint unchanged, allowing a retry with the same replay keys. A clean page
boundary reports `Limited` without adding a loss gap; a hard limit, source change
or read failure has no continuation. Source identity, workspace, all options and
cursor/normalizer versions must match on resumption. Reader and file cursors are
not interchangeable. The serialized native cursor can retain transcript content;
keep it in trusted caller-owned storage and protect it like the selected source.
Its `Debug` representation omits that content.

`stream_jsonl_page` accepts an immutable `Read + Seek` snapshot and a separate
physical-line page budget. `stream_jsonl_file_page` reads one exact selected file
with the same page contract. Both return a `TranscriptPage` containing an outcome
and an optional serializable `TranscriptCursor`. Save the cursor together with
the accepted events, then supply it to the next call with the same source,
workspace and `TranscriptPageOptions`. Resumption seeks to the saved boundary
without parsing the accepted prefix again.

Pages finish complete physical lines, keeping recovered records on the same
line together. Byte spans, line numbers, record ordinals and coverage counts
remain absolute across pages. Nonfinal outcomes are `Limited` with a continuation.
Only EOF can produce `Complete`, and earlier gaps keep the final outcome `Partial`.
Source byte, record and line limits remain cumulative. Hard limits, read failures,
source changes and consumer cancellation do not issue a continuation.

These page APIs frame JSON without schema validators. Generic readers require
the caller to bind each revision to unchanged bytes. File cursors additionally
check the selected path, length and native filesystem revision before resuming.
They describe immutable snapshots. Use the separate journal API below for a
source that is expected to grow.

### Append-only JSONL journals

`transcript::journal` supports repeated polling with generation-scoped record
identities. `poll_jsonl_journal` accepts a `Read + Seek` reader;
`poll_jsonl_file_journal` reads one exact regular file. Both return a
`JournalPoll` whose serializable `JournalCursor` remains available at EOF,
for an empty source, and immediately before an unfinished final line.

Use a caller-owned `JournalIdentity::generation` for one append generation.
Record IDs combine the complete caller identity, decoder version and original
byte span. Commit accepted events, the outcome and cursor together only after
the polling call returns successfully. A source change inside the `PollEnd`
callback can still reject the cursor. Resume with the same identity, workspace
and options; choose a new generation after a rewrite or rotation.

Only newline-terminated physical lines are committed. Partial JSON and split
UTF-8 sequences remain pending without a gap until a later poll observes their
newline. Pending bytes are reread rather than stored in the cursor. Completed
blank and damaged lines advance the cursor; loss receipts remain cumulative.
`JournalEvent::PollEnd` ends a poll, and `JournalStatus::CaughtUp` never claims
that a live producer has finished. `pending_bytes` reports an unfinished tail
when the captured extent has been examined.

Each poll reads only the extent observed when it starts. Appends during callbacks
are left for the next poll. BLAKE3 verifies the accepted prefix before resumption
and the delivered prefix before a continuation is returned, including after the
final callback. File cursors additionally bind the selected path and available
native file identity metadata. Observed rewrites, truncation and replacement
cannot silently reuse an accepted continuation, even when replacement bytes match.

Prefix verification costs O(total accepted bytes) with bounded scratch memory;
only new lines are parsed as JSON. `lines_per_poll` bounds newly framed physical
lines, while source-byte, record-size, line and record-count limits remain
cumulative. Hard limits, read failures and observed source changes withhold
continuation. Consumer errors stop immediately without returning a cursor or
successful outcome. These raw APIs emit inert JSON objects with `ObserveOnly`
authority. The native normalization layer below adds persistent provider state.

### Normalized append-only journals

`transcript::normalized::poll_normalized_jsonl_journal` normalizes newly committed
lines from a growing `Read + Seek` source.
`poll_normalized_jsonl_file_journal` provides the same behavior for one exact
selected regular file. Both return a `NormalizedJournalPoll` containing cumulative
coverage in a `NormalizedJournalOutcome` and an optional serializable
`NormalizedJournalCursor`. Use the raw journal module's `JournalSource` and
`JournalIdentity` to identify one append generation and its caller-selected
workspace.

The supported profiles are `ClaudeCodeProject`, `ClaudeCodeStream` and `CodexExec`.
The default is `ClaudeCodeProject`. Native messages, observations and gaps retain
generation-scoped identities; message replay keys include the original
`JournalRecordId`, native format, normalizer version and projection index. Equal
native session IDs from different sources or principals remain separate, and
messages retain `ObserveOnly` authority.

```rust
use std::io::Cursor;
use franken_agent_detection::transcript::{
    journal::{JournalIdentity, JournalSource, JournalStatus},
    normalized::{
        NormalizedJournalEvent, NormalizedJournalOptions,
        poll_normalized_jsonl_journal,
    },
};

let source = JournalSource {
    identity: JournalIdentity {
        provider: "claude_code".into(),
        principal_id: "selected-account".into(),
        source_id: "selected-live-log".into(),
        generation: "append-generation-1".into(),
        provider_version: "unknown".into(),
    },
    workspace: None,
};
let options = NormalizedJournalOptions::default();
let mut reader = Cursor::new(Vec::<u8>::new());
let mut messages = Vec::new();
let mut emit = |event| {
    if let NormalizedJournalEvent::Message(message) = event {
        messages.push(message);
    }
    Ok(())
};
let empty = poll_normalized_jsonl_journal(
    &mut reader, &source, options, None, &mut emit,
)?;
reader.get_mut().extend_from_slice(concat!(
    r#"{"type":"user","message":{"role":"user","content":"Hello"}}"#, "\n",
).as_bytes());
let appended = poll_normalized_jsonl_journal(
    &mut reader, &source, options, empty.continuation.as_ref(), &mut emit,
)?;
let unchanged = poll_normalized_jsonl_journal(
    &mut reader, &source, options, appended.continuation.as_ref(), &mut emit,
)?;
assert_eq!(unchanged.outcome.status, JournalStatus::CaughtUp);
assert!(unchanged.continuation.is_some());
assert_eq!(messages.len(), 1); // The unchanged poll did not repeat the message.
# Ok::<(), anyhow::Error>(())
```

`NormalizedJournalEvent::PollEnd` finishes one poll. `CaughtUp` describes the
committed lines in the extent observed at its start, even while a native session
remains open. An incomplete JSON or UTF-8 tail waits for its newline without
producing a gap. Repeated polls at the same EOF retain the cursor and do not
repeat messages, observations or gaps; each poll still emits its own `PollEnd`.

The cursor retains per-session message indices, Claude SDK initialization and
result deduplication, and Codex exec turn/item state and pending snapshots.
Temporary EOF does not flush pending native output or produce an
`IncompleteCapture` gap merely because a session remains open. Native terminal
records still apply their usual completion and failure rules. Claude SDK sessions
can interleave; a result for one session does not finish another. Codex exec
progress snapshots wait for item completion or the existing native turn/capture
boundaries, retaining their original record provenance.

`NormalizedJournalOptions` combines `import: NormalizedImportOptions` with a
positive `lines_per_poll` budget. Framing, message and session counts remain
cumulative across polls; retained native-state bounds also survive resumption.
Hard limits produce explicit gaps and withhold continuation. A clean poll-budget
boundary can return `Limited` with a cursor. Journal imports require newline
commitment: `allow_unterminated_final_record` defaults to `false`, and setting it
to `true` is an error.

Persist accepted events, the outcome and the cursor together only after a poll
returns successfully. The same source identity, workspace, options and versions
must be used on resumption. Cancellation leaves the previous checkpoint reusable
with the same replay keys. The cursor can contain retained native text; protect
its serialized form like the source. Reader and file cursors cannot be exchanged.

Append-only growth is allowed, including appends made during callbacks; newly
appended bytes are left for the next poll. Rewriting or truncating accepted bytes,
or replacing the selected file, invalidates resumption. Prefix verification also
covers the final `PollEnd` callback, including native hard-limit receipts. Choose
a new generation after rotation or rewriting previously accepted bytes. Immutable
snapshot imports and their cursors retain their existing revision-bound contract.

`CodexRollout`, `PiAgent` and `OhMyPi` are rejected before source access by these
live APIs. Later native archive records can revise earlier usage, reconcile
duplicate messages or change rollback, branch and context membership. Import
those archives through the immutable normalized snapshot or page APIs, where
reconstruction waits for the selected snapshot's actual EOF.

### Feature flags

| Feature | Enables |
|---|---|
| `connectors` | Connector framework and every connector that needs no extra dependencies |
| `chatgpt-zip` | Read selected ChatGPT account ZIP downloads locally or from a mirror. |
| `chatgpt` | Includes `chatgpt-zip` and AES-256-GCM decryption for ChatGPT desktop v2/v3. Plaintext desktop history and explicit JSON exports work with `connectors`. |
| `antigravity-sqlite` | Optional Antigravity summary titles, workspaces, and parent identities |
| `cursor` | Cursor Composer/legacy SQLite history; native Agent JSONL is available with `connectors` |
| `opencode` | OpenCode SQLite stores. Legacy session, message and part JSON directories are readable with `connectors`. |
| `goose`, `hermes`, `crush`, `devin`, `shelley` | SQLite-backed stores for those agents |
| `zcode` | Schema-aware ZCode CLI / Desktop SQLite transcripts |
| `mcode` | MiniMax Code | Manifest-validated v2 transcripts, with local runtime catalog metadata under the `mcode` feature |
| `maka` | Apache Maka desktop workspace SQLite transcripts |
| `alma` | Local Alma desktop chat threads from a schema-checked SQLite database |
| `t3code` | T3 Code SQLite thread history across provider handoffs and V1/V2 migrations |
| `openclaw-sqlite` | OpenClaw 2 per-agent SQLite transcripts (zstd events included) |
| `openclaw-zstd` | Compressed OpenClaw reset/deletion archives, without SQLite |
| `codex-zstd` | Codex rollouts compressed to `rollout-*.jsonl.zst` (Codex's `local_thread_store_compression`) |
| `dsh` | DeepSeek Harness version 0–4 session logs, including concatenated zstd frames |
| `copilot-vscdb` | Legacy VS Code Copilot chat sessions in `state.vscdb` |
| `pi-sqlite` | `pi_agent_rust` SQLite sessions for the Pi family |
| `pi-durable` | SQLite stores of Pi's experimental durable harness |
| `codebuff`, `grok-bot` | Codebuff / Freebuff shared history; Grok Bot desktop replicas |
| `grok-sqlite` | Unified Grok Build agent-host SQLite sessions; reuses the `cursor` feature's wire reader |
| `qwen-managed` | Qwen Managed Session journals, including compacted snapshot pages, and verified message resources; no SQLite required |
| `all-connectors` | All of the above |

DeepSeek Harness selects the latest session generation and reads each complete append.
Unversioned `session.jsonl` and `session.jsonl.zstd` files with a V0 header
preserve authored prompts (including steering messages), finalized assistant
replies, and linked tool results. Packed streaming deltas do not duplicate replies.
A torn final frame still yields the earlier conversation. The scanner withholds source
completion so the next scan can pick up the finished append. A corrupt frame or
an unsupported required record prevents that session from being emitted.
Actual source I/O failures, premature filesystem EOF, and sources replaced or
changed during scanning request a retry after healthy siblings have streamed.
Consumer cancellation stops immediately. A static incomplete compressed append
remains recoverable; decoder checksum failures keep the existing format-skip
behavior.

SQLite stores are read with [FrankenSQLite](https://crates.io/crates/fsqlite)
opened read-only inside one read transaction, so a live WAL is seen as one
coherent snapshot and nothing is recovered or checkpointed. The database and its
`-wal` are never written. When a `-wal` was copied without its `-shm`, reading it
creates that index file beside it, as stock SQLite does. Alma and MiniMax Code
stores are left untouched instead, and the scan reports them as failed.

Antigravity transcript usage, tool calls, annotation titles, and initial
system-message parent IDs are available with `connectors`. Enabling
`antigravity-sqlite` or another SQLite-backed feature (including `zcode` or
`all-connectors`) additionally reads local
`conversation_summaries.db` for workspaces, titles, and parent IDs. Annotation
titles take precedence over summary titles; the first prompt remains the
fallback. The connector discovers these metadata files and the summary WAL so
mirrors and incremental scans can refresh when only metadata changes.
The durable `conversations/<uuid>.db` and its existing `-wal` are also discovered
as one archival pair. A DB-only or WAL-only update refreshes that conversation;
exact DB/WAL file events also handle deletion. Excluding either member excludes
the pair. These durable files are never opened or decoded, and transcripts remain
the normalized source. Brain-only and conversation-only mirrors do not acquire
durable files outside their copied scope.

Antigravity reports `supports_source_boundaries() == false`: the existing
receipt format cannot track a metadata file that first appears after indexing.
Its boundary API uses the streaming callback fallback, retaining `since_ts`
filtering without reusing an incomplete transcript-only receipt.

Antigravity retains each step's explicit model and four additive usage buckets:
uncached input, output, cache reads, and cache writes. Reasoning is retained
separately and is not added again to `total_tokens()`. A checkpoint without a
model remains unassigned. Identified tool results reference their planner calls
without claiming additional invocations; distinct planner steps and calls
without IDs remain independent. Original `tool_calls` and step indices remain
in message `extra` for hosts that do not store `NormalizedInvocation` directly.
The explicit `extra.cass.tool_call_count`, including zero, controls accounting.
Empty checkpoints and settings-only user records still reset call ownership
before display filtering, so recycled IDs in later turns remain independent.

Tool argument aliases skip decoded null or blank placeholders before falling
back to native `args`, `input`, or nested `function.arguments`. Meaningful
higher-priority values retain precedence, including empty containers and opaque
historical strings. With no usable alternative, the first placeholder remains;
original `tool_calls` are preserved in message metadata.

When `transcript.jsonl` is absent, Antigravity reads `transcript_full.jsonl` as
the sole transcript source. Discovery and incremental freshness use that same
selection. An existing primary remains authoritative, and excluding its path
also excludes the duplicate full transcript. The two files are never combined.

Selected transcript open/read failures are reported to the scan caller. Healthy
conversations still stream before the connector returns the first original I/O
error with a failure count. Collecting scans return an error instead of a partial
vector, and conversation-callback errors stop immediately. Empty, malformed,
oversized, and optional-metadata skips retain their existing behavior.

Antigravity enforces the 100 MiB transcript limit while reading the opened file,
with at most one extra probe byte. Files that grow after metadata is checked
remain bounded. An oversized read discards the entire transcript instead of
emitting a partial conversation; corrupt-line recovery within the budget remains
available.

Parent IDs use the conversation's identity namespace (`ide/<uuid>` for IDE
stores and bare UUIDs for CLI/relocated stores), with the original parent saved
as `metadata.raw_parent_conversation_id`. Corrupt summary parent IDs cannot
override a valid initial system-message sender. Remote mirrors can use JSONL
and annotation metadata; they never open the optional summary SQLite store.
Exact transcript, annotation, summary DB/WAL, and durable DB/WAL roots support targeted
file events. A removed optional sidecar also refreshes its owner when selected
as a scan root; timestamp-only base scans need a full scan or such an event to
observe metadata deletions.

SSH mirror roots retain both IDE and CLI stores when a copied `.gemini` tree
contains both. The configured source identity preserves product namespaces and
conversation UUIDs in basename-preserving and contents-only copies, even when
the local path omits `.gemini`. Metadata belongs to a copied product base;
brain-only and conversation-only mirrors cannot inherit unrelated sidecars from
their transport container. Hosts must retain the original mirror context when
narrowing events: `ScanRoot::with_path` intentionally clears transport identity,
so an opaque event path alone cannot recover a missing product namespace.

Overlapping roots select one owning source context for each conversation before
freshness filtering. Qualified mirror identity takes precedence over structural
fallback; narrower declared provider scope and configured path depth select
between qualified roots. Broad roots still contribute nonoverlapping histories.
Metadata file events refresh only conversations whose selected scope owns that
path, preserving the owner's identity, provenance, and workspace mappings.

Ancestor directory aliases share one conversation owner and one discovered
source identity. Antigravity caches canonical parent-directory identities for
each scan while retaining the selected source's original paths and provenance.
Deleted sidecar events use the same identity resolution and still require the
selected owner's metadata scope and exclusion policy.

### Coverage

| Slug | Agent | Storage read |
|---|---|---|
| `aider` | Aider | `.aider.chat.history.md` |
| `amp` | Amp | thread JSON |
| `antigravity` | Antigravity IDE and `agy` CLI | transcripts and conversation stores |
| `chatgpt` | ChatGPT desktop and exports | native conversation JSON, exact export arrays and numbered export shards |
| `claude` | Claude Code | session JSONL (`CLAUDE_CONFIG_DIR`, `XDG_CONFIG_HOME` aware) |
| `clawdbot` | Clawdbot | session JSONL |
| `cline` | Cline | task JSON |
| `codebuff` | Codebuff / Freebuff (one shared store) | `~/.config/manicode` chats |
| `codex` | Codex CLI | rollout JSONL (`.jsonl.zst` with `codex-zstd`) |
| `continue` | Continue IDE / CLI | native session JSON snapshots |
| `copilot` / `github-copilot` | VS Code Copilot Chat | chat-session JSON and append logs; legacy `state.vscdb` |
| `copilot_cli` | Copilot CLI | session event logs |
| `craft_agent` | Craft Agents | Workspace session JSONL, including registered external workspaces and macOS `workspaces.noindex` |
| `crush` | Charm Crush | SQLite |
| `cursor` | Cursor | `state.vscdb` and agent transcripts |
| `devin` | Devin CLI | `sessions.db` (detection-only without `devin`) |
| `factory` | Factory Droid | session JSONL |
| `gemini` | Gemini CLI | session JSON and event-sourced JSONL |
| `goose` | Goose | `sessions.db`, legacy JSONL and explicitly selected JSON exports |
| `grok` / `grok_bot` | Grok Build CLI / Grok Bot desktop | legacy session logs and native agent-host SQLite with `grok-sqlite` / rolling replicas |
| `hermes` | Hermes Agent | `state.db` |
| `kiro-sqlite` | Kiro CLI 1.x | Directory-scoped conversations in `kiro-cli/data.sqlite3` |
| `kimi`, `kiro`, `qwen`, `vibe`, `muse` | Kimi Code, Kiro CLI, Qwen Code, Mistral Vibe, Muse Code | their session logs |
| `omp` | Oh My Pi | session JSONL, profiles and XDG layouts |
| `openclaw` | OpenClaw | active and archived session JSONL; OpenClaw 2 SQLite |
| `opencode` | OpenCode | Legacy JSON directories, selected 1.x and 2.x session export JSON, and `opencode.db` |
| `openhands` | OpenHands | conversation event JSON |
| `pi_agent` | pi-mono and `pi_agent_rust` | session JSONL; SQLite sessions with `pi-sqlite` |
| `dsh` | DeepSeek Harness | Version 0–4 session logs under `$DSH_HOME/sessions` (default `~/.dsh/sessions`), with the `dsh` feature |
| `bonsai` | Bonsai desktop | Pi v4 JSONL archives with `connectors`; migrated SQLite stores with `pi-durable` |
| `pi_durable` | Pi durable harness | `main.jsonl` commit logs; `session.sqlite` with `pi-durable` |
| `prime_agent` | Prime Agent | session JSONL |
| `shelley` | Shelley | `shelley.db` |
| `windsurf` | Windsurf Cascade | Plaintext hook transcripts in `~/.windsurf/transcripts` and selected Download Trajectory Markdown files |
| `mcode` | MiniMax Code | Manifest-validated v2 transcripts, with local runtime catalog metadata under the `mcode` feature |
| `maka` | Apache Maka | Reads the desktop workspace `runtime.sqlite` session projection with the `maka` feature |
| `alma` | Alma desktop 0.4.977 | Local `chat_threads.db` with the `alma` feature |
| `t3code` | T3 Code | Workspace threads from V1 and V2 SQLite projections with the `t3code` feature |
| `zcode` | ZCode CLI / Desktop | `~/.zcode/cli/db/db.sqlite` and explicit database overrides |

OpenCode can index a portable 1.x `opencode export` or 2.x `opencode session export` file. Pass its `.json` path as a scan root. Exported messages retain their recorded order, model and token metadata, tool calls, and workspace. When a native store and an export share a session ID within one origin, the native store takes precedence.

OpenCode also accepts exact native legacy `session`, `message`, and `part` JSON
paths from file watchers. A message or part event refreshes its owning session,
including deletion events whose remaining files have older modification times.
Event-only scans stay within that native store, preserve the event's origin and
workspace mapping, and do not fall back to unrelated default databases. A remote
copy scoped to one legacy leaf cannot reconstruct its missing sibling trees.

OpenCode retains measured assistant API work even when the saved reply has no
visible text or tool calls. Those records have empty content and
`extra.cass.usage_only = true`, keeping message identity, serving model and token
buckets available to conversation accounting. Native zero-initialized pending
counters and invalid usage values retain their existing skip behavior. This
projection applies to legacy files, portable exports and SQLite messages.

Windsurf indexes the plaintext JSONL files saved by Cascade's
`post_cascade_response_with_transcript` hook. Each trajectory retains its native
filename ID, user prompts, planner replies, command output, file actions, and
recorded MCP invocations. Search can ingest a complete home, the transcript
store, or a single watched trajectory, including remote copies. It reads existing
snapshots locally. To index a conversation saved with **Download Trajectory**,
pass the exported `.md` file as a scan root. The reader recognizes Cascade’s
export header and preserves user and planner turns, including fenced code.

MiniMax Code reads the v2 format documented for CLI and Desktop 0.8.3 in
[CASS #591](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/591).
It resolves `MINIMAX_DATA_DIR`, then `MAVIS_DATA_DIR`, then `~/.minimax`.
The base `connectors` feature reads standalone manifest/transcript pairs.
Enable `mcode` to scan a live store with `v2/sqlite/runtime-state.sqlite`.
The catalog supplies visibility, parentage, title, workspace, and unambiguous
per-turn usage. Live visibility comes from the producer’s version 3 columnar
session records. Manifest, transcript and catalog observations are checked
through successful delivery, including the only or last callback and newly
appearing SQLite sidecars. Changes require a retry after independent healthy
sessions have streamed; consumer cancellation stops immediately. Empty
projections also recheck catalog visibility. Hidden sessions and unrecognized
catalog records are skipped. Set `CASS_SKIP_SUBAGENTS=1` to
omit child sessions. Detached transcripts carry only the metadata in their files.

Discovery returns admitted `messages.jsonl` and sibling `manifest.json` files.
The runtime database contains operational data. Hosts performing raw mirroring
should use `is_mcode_container` to identify it and its sidecars, including
renamed copies. Database and WAL changes can update the search projection
without touching a transcript, so live stores use conservative streaming
without per-transcript resume receipts.

Maka discovers `Maka/workspaces/<workspace>/runtime.sqlite` and its lowercase
profile spelling under the platform configuration directory. The reader supports
the desktop session schema reported in [CASS #570](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/570).
It emits prompts, assistant reasoning and replies, tool calls and linked results
in journal order, and associates recorded usage with the owning turn. It checks
chunked records against their SHA-256 digests. Detection requires the session
and migration tables. Deleted sessions are omitted and `CASS_SKIP_SUBAGENTS`
filters child sessions. The database also contains capability grants and other
operational data. Hosts must exclude the database and sidecars from raw mirroring
with `is_maka_container`, including renamed copies and sidecars selected under
another provider. The connector accepts local sources only.
Streaming delivers healthy sessions even when another session in the same
workspace has damaged metadata or transcript records. Such a scan still returns
an error identifying the failed session so the caller can retry it; consumer
callback errors stop delivery immediately.

Alma opens `~/Library/Application Support/alma/chat_threads.db` on macOS.
On other platforms, select a local database explicitly. The reader checks
the observed 0.4.977 schema and reads non-incognito threads. It follows the
saved active message path when available, preserves tool calls, and indexes
attachment filenames without embedded file contents. Scheduled threads and
scheduled deliveries into interactive chats are skipped by default. The
surrounding conversation stays searchable. Set `CASS_ALMA_INCLUDE_CRON=1`
to include scheduled messages, identified by `extra.is_cron`.
The database also holds credentials and desktop activity. Hosts that mirror
raw files should exclude the database and its sidecars with
`is_alma_container`. Alma has no remote probe paths.

T3 Code discovers `userdata/statev2.sqlite` under `T3CODE_HOME` or `~/.t3`,
falling back to `state.sqlite` when the V2 store is absent. Explicit file roots
select that database, including its WAL. Thread IDs, project workspaces and UTC
timestamps survive provider handoffs. Pending imports combine legacy and V2
messages by their native IDs. Completed imports use V2 messages, and V2 thread
deletions suppress older copies. Search includes finished assistant replies and
authored prompts. T3’s generated notices and attachment-only prompts are filtered,
and newer stores supply the readable text of citations. Set `CASS_SKIP_SUBAGENTS=1`
to omit threads marked as subagents. The database also holds pairing and runtime
state, so the registry publishes no raw remote probe and the connector accepts
local roots only.

T3 Code streams healthy selected databases before reporting a source read
failure, with the original error and failure count available for retry. Consumer
errors stop immediately, and collecting scans never return a successful partial
result. Overlapping database, WAL and directory selections share one physical
source; the most specific selection supplies its workspace mapping even through
directory or file aliases.

Craft Agents reads the active installation under `CRAFT_CONFIG_DIR` or
`~/.craft-agent`. It follows local workspace registrations in `config.json` and
reads `sessions/<id>/session.jsonl`. You can also select a single workspace,
sessions directory, session directory, or transcript. Detection also reports the
sessions directories of workspaces outside the configuration directory, so that a
host can watch them. The connector retains
authored messages, tool calls and results, plans, session titles, and working
directories. Attachment-only messages retain their filenames, and portable session
paths expand in message text and tool arguments. Token totals belong to the
conversation. Hidden sessions, unsent
drafts, auth requests and cloud-evicted macOS files are skipped.
`CASS_SKIP_SUBAGENTS` also skips sessions with a parent. The config directory
contains credentials and has no raw remote probe.

Craft reads large histories one physical record at a time and reports progress
during long reads. The opened file and selected path must retain the same revision
through delivery. Oversized individual records and real read failures discard the
affected conversation while healthy siblings can still stream. Recovered malformed
interior rows remain visible through skipped-row metadata and withhold completion.

Explicit remote copies can select one Craft workspace, its sessions directory,
one session directory, or one `session.jsonl`. The selected source stays scoped:
copied configuration and credential roots are rejected, and remote scans never
follow workspace registrations. `metadata.cass.session_path_original` preserves
the original session directory for portable `{{SESSION_PATH}}` placeholders;
direct remote roots without transport mapping use the recorded workspace and
session ID. Recorded `~` paths remain literal until an explicit workspace
mapping is applied, and the source origin and platform stay attached.

Pi-family transcripts keep every branch of a session (abandoned branches stay
searchable), and each message records whether it is on the active branch and
in the active model context, with summaries, injected context and shell runs
labeled by kind.

Pi and OMP read complete JSONL sessions larger than 100 MiB. Each physical
record remains capped at 100 MiB, and reads stop at the opened source's byte
length, with concurrent changes reported for retry. Files of at least 32 MiB
use compact `extra` metadata: full searchable text and structured tool arguments
remain in their normalized fields, while repeated text, encoded media, prompt
checkpoints and opaque extension payloads are released during parsing. Branches,
active context, titles, workspace bindings, usage counters, attachment descriptors
and tool-result identities are preserved. `extra.cass.compact_extra` identifies
these messages. Smaller JSONL files retain the existing raw-extra contract.
Long reads invoke the configured progress tick, and changed or oversized-record
sources cannot receive successful completion receipts.

Pi, OMP and durable model messages retain native image-only prompts and tool
results as bounded `[image: image/png]` placeholders. Mixed text and images keep
their recorded order. `extra.cass.attachments` records each image's MIME type and
content index; native SQLite references also retain their recorded digest and
size without loading the image bytes. Searchable text and these descriptors
contain no encoded image data. Raw `extra` message content is preserved outside
the large-JSONL compact mode described above.

Native Pi audio and video blocks also retain media-only prompts, assistant
replies and tool results, including durable model messages. Searchable
placeholders carry the MIME type and an optional printable filename, bounded
to 120 characters. `extra.cass.attachments` preserves their content positions
and recorded blob references without reading external media. Mixed text,
images, audio and video keep their original order and tool-call association.

Pi and OMP preserve standalone operation usage, including cache warming, as
empty-content system messages marked `extra.cass.usage_only`, with their category
in `extra.cass.usage_kind`. Their own model, provider and counters remain in
`extra`, and `extra.cass.in_active_context` is false. Pi, OMP and the durable-store
connectors also retain empty assistant replies with valid usage, including
aborted calls. `extract_tokens_for_agent` counts each producer usage record once,
including cache-only consumption and reported zero counters.

OMP's native `model_usage` records retain charges for discarded assistant turns
and separately billed calls, with `purpose` as the usage category. Completion,
judgment, cache-refresh and timing details remain in raw `extra` metadata outside
large-JSONL compact mode; reported billing counters remain available in both modes.
Late records honor the producer's `activeLeafId` selection instead of moving the
active conversation to the billing record's branch; an explicit null selection
keeps the archive while selecting an empty context.

For `pi_agent_rust`, an explicitly empty saved `leafId` selects the root: archived
messages remain searchable but none belongs to the active context. Session-wide
`pi.session.workdir.v1` records resolve a reattached workspace independently of
the active branch, preserving the immutable header directory as provenance.
The latest reserved workdir record wins; invalid or unknown versions retain
history with an unassigned workspace instead of reviving a stale binding.
Remote workspace mappings apply after the saved binding is resolved, including
archives originating on another operating system. OMP's existing semantics
remain unchanged.

ZCode reads the schema verified for CLI 0.17.1 / Desktop 3.18.2 in
[CASS #573](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/573).
It retains visible text, reasoning, tool calls/results and attachment metadata,
filters injected or hidden messages and soft-deleted sessions, and honors
`CASS_SKIP_SUBAGENTS`. Direct message usage is counted once; per-turn usage is
a fallback only when that turn has no direct counters. Credentials, settings,
runtime prompt snapshots, rollout logs and inline attachment data are excluded.
Hosts must also exclude the physical database and its SQLite sidecars from raw
mirroring, regardless of the provider label; `is_zcode_container` supports that
check even when a newer transcript schema is not yet readable. OpenCode rejects
ZCode containers instead of claiming their overlapping table names.

ZCode incremental scans use database and WAL commit freshness and reconstruct
complete conversations in one read transaction. Corrections to old replies,
titles and usage are retained even when their recorded timestamps do not change.
Exact database and sidecar selections remain scoped to the owning store,
including removed WAL events. Excluding the database, WAL, SHM or rollback
journal skips the whole store before schema admission. Failed stores require a
retry after healthy histories have streamed; consumer errors stop immediately.
Source boundaries retain the conservative streaming fallback because an earlier
database-only receipt cannot certify a WAL that appears later.

Bonsai indexes its per-session SQLite databases under the platform configuration
directory, including `~/Library/Application Support` on macOS. Authored prompts
and host-injected context remain separately searchable as user and system
messages. Root titles follow user renames and session-document revisions.
Workspace attribution uses the recorded agent directory, system working directory,
cwd transitions, and initial session directory in that order. Live WAL changes
refresh the owning database. The connector uses streaming without resume
receipts because a WAL can appear after a database-only scan. Historical
unmigrated v4 JSONL files (storage version 1) are readable with `connectors`.
The archive reader replays complete transactions. When a migrated SQLite twin
exists it owns that session, including scans triggered by its old JSONL path.

Historical v4 archives can exceed 100 MiB in aggregate. The reader projects one
physical transaction at a time, keeping its original source-line identity and
a 100 MiB limit per transaction (including its line terminator). Reads stop at
the opened source's byte length and probe EOF; the shared snapshot checks
require a retry if that source changes. An unterminated final transaction
remains uncommitted, while malformed committed transactions and read failures
discard the whole source's reconstruction.

Archives of at least 32 MiB use compact extras and normalize each transaction
immediately, avoiding a second retained copy of the full history. Searchable
text, tool arguments, image descriptors, branch identity and authoritative
ledger rows remain available. Final session names and branch tips are applied
after replay, and long reads report progress throughout ingestion.

Historical v4 image-only prompts and tool results remain searchable as bounded
`[image: image/png]` placeholders. Mixed content retains its recorded order,
and `extra.cass.attachments` keeps each image's MIME type and original block
index. Encoded images, opaque signatures and unrelated model-envelope fields
are excluded from the normalized output; tool arguments and identities remain.

Historical Bonsai v4 accounting follows the committed usage ledger. Linked
calls, standalone summary attempts, manual adjustments and legacy-import totals
each produce one empty-content system record marked `extra.cass.usage_only`.
Transcript messages keep their original content and attribution, while token
extraction returns `TokenDataSource::Suppressed` for their repeated counters and
estimates. A fork's copied replies therefore add no charges when its ledger is
empty. Billing records stay outside branch/context selection; standalone rows
have no inferred model, and the format supplies no billing timestamp. Malformed
committed counters require a retry instead of authorizing incomplete totals.

## Design goals

1. Keep output stable for downstream tooling and snapshot tests.
2. Keep behavior explicit: connector normalization, unknown slugs, unsupported
   store versions and incomplete sources are reported, never guessed at.
3. Stay local and read-only: filesystem and read-only SQLite access only.
4. Stay runtime-neutral with a synchronous API.

## Installation

For detection only:

```toml
[dependencies]
franken-agent-detection = "0.4"                                          # detection
```

For the full parsing layer:

```toml
[dependencies]
franken-agent-detection = { version = "0.4", features = ["all-connectors"] } # parsing
```

From source:

```bash
git clone https://github.com/Dicklesworthstone/franken_agent_detection
cd franken_agent_detection
cargo test --all-features
```

### Toolchain & MSRV

- **Default detection-only build (`default = []`, `rust-version = "1.85"`)**: uses standard Rust 2024 edition syntax with zero optional dependencies (verified with `cargo +1.85 check --lib --no-default-features`).
- **Non-SQLite connector features (`connectors`, `codex-zstd`, `chatgpt`, `codebuff`, `grok-bot`)**: use Rust `1.88+` `let`-chains (verified with `cargo +1.88.0 check --lib --no-default-features --features connectors,codex-zstd,chatgpt,codebuff,grok-bot`).
- **SQLite-backed connector features** (`cursor`, `opencode`, `goose`, `hermes`, `crush`, `devin`, `shelley`, `openclaw-sqlite`, `pi-sqlite`, `pi-durable`, `all-connectors`): depend on `frankensqlite` (`0.5.1`) and `asupersync` (`0.6.2`). Verified on the repository's pinned `rust-toolchain.toml` (`nightly-2026-08-31`) as well as stable Rust `1.99.1` (`RUSTFLAGS="" cargo +1.99.1 test --lib --all-features`).
- **Repository `.cargo/config.toml`**: sets `rustflags = ["-Z", "threads=4"]` for the pinned nightly toolchain; pass `RUSTFLAGS=""` if building with a stable compiler inside a checkout of this repository.

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `UnknownConnectors` error | Connector slug not recognized | Use known slugs (`codex`, `claude`, `omp`, `gemini`, …) |
| Empty detection results | No roots exist on this machine | Set `include_undetected = true` to inspect evidence |
| A connector scans nothing | Its storage needs a cargo feature (SQLite, crypto) | Enable the feature from the table above, or `all-connectors` |
| Non-deterministic tests | Real home-dir probing | Use `root_overrides` / explicit `ScanRoot`s over temp directories |
| Stack overflow in SQLite tests | fsqlite's large debug-mode futures | `.cargo/config.toml` sets `RUST_MIN_STACK`; keep it when vendoring |
| `-Z threads=4` or `asupersync` MSRV error on stable | Building repository checkout or SQLite features without `rust-toolchain.toml` | Let `rustup` select `rust-toolchain.toml`, or pass `RUSTFLAGS=""` when building non-SQLite features on stable `1.88+` |

## Limitations

- Default probe roots are opinionated; custom layouts need overrides or
  explicit scan roots.
- No background watching; scans run only when called (`since_ts` makes them
  incremental, source boundaries make them resumable).
- Remote SQLite stores are not read: a live database and its WAL cannot be
  synced as one consistent snapshot. Index them on their own host.

## About Contributions

> *About Contributions:* Please don't take this the wrong way, but I do not accept outside contributions for any of my projects. I simply don't have the mental bandwidth to review anything, and it's my name on the thing, so I'm responsible for any problems it causes; thus, the risk-reward is highly asymmetric from my perspective. I'd also have to worry about other "stakeholders," which seems unwise for tools I mostly make for myself for free. Feel free to submit issues, and even PRs if you want to illustrate a proposed fix, but know I won't merge them directly. Instead, I'll have Claude or Codex review submissions via `gh` and independently decide whether and how to address them. Bug reports in particular are welcome. Sorry if this offends, but I want to avoid wasted time and hurt feelings. I understand this isn't in sync with the prevailing open-source ethos that seeks community contributions, but it's the only way I can move at this velocity and keep my sanity.

## License

MIT
