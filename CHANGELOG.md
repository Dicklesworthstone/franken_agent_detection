# Changelog

All notable changes to **franken-agent-detection** are documented here.

Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Versioning follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Repository: <https://github.com/Dicklesworthstone/franken_agent_detection>
Crate: <https://crates.io/crates/franken-agent-detection>

> **Release vs. tag** (checked 2026-11-21 against GitHub Releases, git tags, and crates.io): the latest
> release in this changelog is `v0.4.1` (2026-11-21). `v0.3.10` is a git tag and crates.io version
> (2026-10-11) without a GitHub Release page. GitHub Release pages exist for
> [`v0.4.1`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.4.1),
> [`v0.4.0`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.4.0),
> [`v0.3.11`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.11),
> [`v0.3.9`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.9),
> [`v0.3.8`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.8),
> [`v0.3.3`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.3),
> [`v0.3.1`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.1),
> [`v0.3.0`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.0),
> [`v0.2.4`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.2.4),
> [`v0.2.3`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.2.3),
> [`v0.2.2`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.2.2),
> [`v0.2.1`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.2.1),
> [`v0.2.0`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.2.0),
> [`v0.1.10`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.10),
> [`v0.1.9`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.9),
> [`v0.1.7`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.7),
> [`v0.1.6`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.6),
> [`v0.1.5`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.5), and
> [`v0.1.4`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.4).
> `v0.3.2` and `v0.3.4` through `v0.3.7` are git tags and crates.io versions without
> GitHub Release pages. `v0.1.1`, `v0.1.2`, and `v0.1.3` are git tags without GitHub
> Release pages; do not invent them. crates.io has every version from `0.2.0` through
> `0.4.0`, plus `0.1.0`, `0.1.1`, `0.1.3`, `0.1.7`, `0.1.8`, and `0.1.10`; `0.1.2`,
> `0.1.4`, `0.1.5`, `0.1.6`, and `0.1.9` were never published there. `0.1.0` and `0.1.8`
> have no git tag, and there is no `v0.1.8` GitHub Release.

Scope window: 2026-02-15 through HEAD
[`4f60c71`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/4f60c71e8b2c6016ffd928b339ec6848b1466666)
(2026-08-19) for the historical reconstruction below. The current Unreleased
window is since `v0.4.1` (2026-11-21).

## Version Timeline

| Version | Kind | Date | Summary |
|---------|------|------|---------|
| [`v0.4.1`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.4.1) | GitHub Release | 2026-11-21 | Codebuff / Freebuff detection and default scans follow the native `FREEBUFF_CONFIG_DIR` store relocation. |
| [`v0.4.0`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.4.0) | GitHub Release | 2026-11-21 | Host-approved Codex abandoned-tail recovery (`CodexConnector::with_incomplete_tail_recovery`, `CASS #560`), bounded torn-prefix JSONL suffix recovery (`pub mod connectors::jsonl`, `CASS #553`), database-backed virtual session exclusion resolution (`CASS #554`), ChatGPT `audio_transcription` voice indexing with stable `chatgpt_message_id` (`CASS #552`), OpenClaw selected-file scope, source-freshness native reconciliation, and per-store migration isolation (`CASS #350/#543`), lockstep `frankensqlite` `0.5.1` + `asupersync` `0.6.2` upgrade, and strict Clippy/rustdoc/feature-matrix cleanup. |
| [`v0.3.11`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.11) | GitHub Release | 2026-11-03 | Public `canonical_connector_slug` with alias-aware agent rewrites, 34-connector token, model and invocation attribution with conformance gates, Continue IDE/CLI connector, Cline SDK sessions, Qwen subagents, Copilot/Amp/Crush usage, Vibe native turns, 15-provider remote mirror discovery (`CASS #520`), 18-provider `CASS_EXCLUDE_PATHS` + per-source boundary hooks, Pi/OMP env-override symmetry, and 34-connector schema/metamorphic conformance laws. |
| `v0.3.10` | Git tag / crates.io | 2026-10-11 | `sqlite_sync::shutdown_driver()` for clean Windows runtime exit (`CASS #519`) and full error chains on OpenCode SQLite read warnings. |
| [`v0.3.9`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.9) | GitHub Release | 2026-10-11 | Qwen native JSONL, Cline native tasks + usage, Gemini/Kimi usage, Claude 32 MiB reply IDs, pre-parse `CASS_EXCLUDE_PATHS` validation, shared `JsonlLines` I/O discard, and custom root detection overrides. |
| [`v0.3.8`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.8) | GitHub Release | 2026-10-08 | `CASS_EXCLUDE_PATHS` matches relative, `..`, and symlink-alias spellings (`cass 0f1k0`). |
| `v0.3.7` | Git tag / crates.io | 2026-10-07 | `pi_durable` connector, Pi/OMP archive fidelity + branch provenance, `pi_agent_rust` SQLite sessions (`pi-sqlite`), resumable source boundaries, and Pi/OMP token extraction. |
| `v0.3.6` | Git tag / crates.io | 2026-10-07 | Compressed Codex rollouts (`.jsonl.zst` via `codex-zstd`, `cass #513`) and case-insensitive rollout extension matching. |
| `v0.3.5` | Git tag / crates.io | 2026-10-05 | Codebuff / Freebuff continues past individual unparseable transcripts and reports failure counts (`cass #511`). |
| `v0.3.4` | Git tag / crates.io | 2026-10-05 | Codebuff / Freebuff native locale time-of-day timestamps fall back to message-ID epoch ms (`cass #511`). |
| [`v0.3.3`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.3) | GitHub Release | 2026-09-28 | OpenCode 2.x `session_v2`/`session_message` indexing (`cass #504`) and OpenClaw zstd-compressed SQLite events (`GH #25`). |
| `v0.3.2` | Git tag / crates.io | 2026-09-26 | Configurable Codex rollout admission byte budget (`set_codex_rollout_byte_budget`). |
| [`v0.3.1`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.1) | GitHub Release | 2026-09-25 | Claude Code mid-turn queued prompts (`cass #500`), Codex/Pi `CASS_EXCLUDE_PATHS`, streaming 100 MiB read caps, and Codex primary source integrity. |
| [`v0.3.0`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.0) | GitHub Release | 2026-09-16 | Shared Codebuff / Freebuff history, SQLite 0.4.1 and Asupersync 0.5 migration, unwind-safe read transactions, and bounded crate contents. |
| [`v0.2.4`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.2.4) | GitHub Release | 2026-09-10 | Copilot CLI workspace restoration, explicit Cursor workspace attribution, exact Prime watch roots, and Grok Bot desktop replicas. |
| [`v0.2.3`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.2.3) | GitHub Release | 2026-09-07 | Devin CLI connector; Antigravity IDE store, Claude `CLAUDE_CONFIG_DIR`/`XDG_CONFIG_HOME` detection, muse/goose/hermes/crush scan scoping, Codex token usage, Claude tool results, Cursor/OpenCode dedupe, 100MB scan cap everywhere. |
| [`v0.2.2`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.2.2) | GitHub Release | 2026-08-24 | Cross-connector audit fixes (opencode, muse, clawdbot, chatgpt, amp, aider, copilot-cli, cursor, grok); registry invariant hardening. |
| [`v0.2.1`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.2.1) | GitHub Release | 2026-08-23 | Fresh-eyes fixes: pi-family discovery preserves scan-root provenance; registry invariant tests. |
| [`v0.2.0`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.2.0) | GitHub Release | 2026-08-23 | First-class Oh My Pi (`omp`) connector; shared pi-family wire parser; dep refresh (aes-gcm 0.11, base64 0.23, fsqlite 0.3.8 + asupersync 0.4.9). |
| [`v0.1.10`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.10) | GitHub Release | 2026-08-16 | Muse Code, Grok Build, Kimi current layout, Oh My Pi, OpenCode scan perf. |
| [`v0.1.9`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.9) | GitHub Release | 2026-07-02 | Codex `output_text` / `response_item` tool-call capture (#13). |
| [`v0.1.7`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.7) | GitHub Release | 2026-05-17 | See Release page; not reconstructed as a wave in this file. |
| [`v0.1.4`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.4)–[`v0.1.6`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.6) | GitHub Releases | 2026-05-16 | See Release pages; not reconstructed as waves in this file. |
| `v0.1.3` / `v0.1.2` / `v0.1.1` | Git tags (not GitHub Releases) | 2026-03-22 / 2026-03-02 / 2026-02-22 | Tag-only; no Release pages. |
| `v0.1.0` | crates.io only (no git tag) | 2026-02-16 | Initial public release: synchronous `detect_installed_agents()` probes and the JSON `InstalledAgentDetectionReport` for 9 detection-only connectors. |

---

## [Unreleased]

### Added

- **Scan errors tell a session that is being written from a broken one.**
  A scan that finds a source changed under it delivers the others and returns an
  error, as before. That error now carries `UnreadSources`: `changed` lists the
  sources written, replaced or removed during the scan, and `failed` counts the
  rest. A host can leave the changed ones for its next scan instead of reporting
  the whole connector as failed. The reported cause is a real failure if there
  is one.

- **Hermes: read only the sessions of a store that changed.**
  `HermesConnector::read_store` delivers the sessions whose digest the host does
  not already hold and returns the digests for its next read, so a host need not
  parse a whole profile again after every message. A digest covers the session
  row, its workspace and profile, and the count, IDs, timestamps and visibility
  of its messages, with Hermes' own `transcript_revision` for messages rewritten
  in place. A store whose schema does not count those rewrites is read in full.
  A session that cannot be read is reported without losing the others.

- **Transcript import: normalize Codex exec stdout with exact provenance.**
  Add the explicit `CodexExec` profile for completed native messages and tool
  results, preserving completion-record byte spans, caller-qualified replay
  identities and independent source/session limits. Keep progress and cumulative
  thread usage as observations. Report failed, unfinished, malformed and
  unsupported capture content as coverage gaps, bound tracked item identities,
  and retain selected/discovered-file checks and immediate cancellation.
  Existing Claude profiles retain their projection and lifecycle behavior.

- **Copilot: retain native request attachments and attachment-only turns.**
  Project explicit image/file/directory descriptors and pasted code from
  `variableData.variables` across shared native session readers. Preserve
  original variable indexes, request attribution and omission status without
  copying binary/resource payloads. Respect hidden prompts and turns, retain
  authored-prompt title priority, and keep compact searchable metadata.

- **Kimi: retain delegated Python agent histories.** Project native
  `SubagentEvent` envelopes into the parent timeline with bounded agent
  lineage and independent step accounting. Preserve child prompts, reasoning,
  tools and replies; keep relayed usage informational and suppress duplicate
  token/call counts. Qualify native child IDs by owning session and include
  admitted parent state in discovery, metadata refresh and delivery checks.
  Preserve copied-subtree identity and metadata exclusions.

- **Codebuff / Freebuff: ingest complete large native chat arrays.** Project
  one bounded message at a time, removing the aggregate 100 MiB cutoff and the
  duplicate raw conversation allocation. Keep per-message limits, byte progress,
  strict complete-array validation and native message/tool/credit semantics.
  Validate the transcript and admitted state through final delivery, retaining
  healthy sibling chats and immediate consumer cancellation on source changes.

- **Copilot: refresh native sessions when workspace metadata changes.** Share
  source selection across discovery and scanning, scope existing and deleted
  `workspace.json` events to their owning storage directory, honor sidecar
  exclusions, and reject metadata changes through callback delivery. Preserve
  generation deduplication and exact-event provenance and workspace rewrites.

- **Cursor: ingest complete large native Agent histories.** Remove the
  aggregate 100 MiB cutoff for JSONL and legacy text transcripts, and normalize
  JSONL records as they arrive. Preserve all authored turns and tool activity
  while retaining per-line and text-section limits, opened-source bounds,
  transcript/workspace snapshot checks and byte progress. Large readable
  transcripts retain CLI session ownership during scans and discovery.

- **Copilot: replay complete large native VS Code append logs.** Remove the
  aggregate 100 MiB cutoff and apply snapshot, set, push and delete entries as
  they are read. Move live payloads instead of retaining superseded raw history.
  Keep the 100 MiB physical-record limit, opened-source byte budget, progress
  callbacks, final-line tolerance and source mutation checks. Flat JSON
  snapshots keep their existing whole-document bound.

- **Grok: retain native image/file-only turns.** Preserve AI-SDK image and
  file parts as searchable placeholders with bounded MIME/name descriptors and
  original content indexes, without retaining encoded bytes or attachment URLs.
  Keep mixed-part order, message/model identity and adjacent tool links. Prefer
  authored user text for fallback titles while preserving attachment-only
  sessions and explicitly saved titles.

- **OpenClaw: retain complete large reset and deletion archives.** Plain
  archives no longer inherit the 100 MiB aggregate cutoff; compressed archives
  follow the native 4 GiB decoded-byte ceiling. Bound input to the opened file
  length, retain per-record and decoder-window limits, and report progress on
  decoded bytes. Source changes and incomplete frames still fail the source
  while healthy siblings stream, without issuing failed completion receipts.

- **Bonsai: ingest complete large v4 archives.** Remove the aggregate 100 MiB
  cutoff and project bounded transactions as they are read, so long screenshot
  histories retain their tail, images and usage ledger. Keep physical source
  lines, atomic committed-write validation and torn-tail handling, with an
  opened-source byte budget and the existing snapshot checks.

- **OpenHands V0: recover native model-response accounting.** Preserve model
  attribution and reported prompt/completion usage from persisted tool-call
  responses, counting repeated copies once per response ID. Retain valid
  charges for empty finish/thinking and condensation-request actions. Keep
  cache subsets within the reported prompt total, preserve tool invocations
  on suppressed siblings, and mark malformed or conflicting accounting
  without treating cumulative session metrics as per-call usage.

- **Bonsai: retain image-only v4 history.** Preserve native image-only prompts
  and tool results, including mixed text/image order and abandoned branches.
  Emit bounded placeholders and attachment descriptors with original block
  indices without copying encoded media or opaque signatures. Keep tool
  identities, structured arguments and authoritative ledger accounting.

- **Bonsai: reconstruct native v4 usage accounting.** Read committed ledger
  rows for linked model calls, standalone summary attempts, manual adjustments
  and legacy-import totals. Preserve zero and cache-only charges and signed
  adjustments. Keep transcript copies searchable while suppressing their
  repeated counters and estimates, including forks with an empty ledger.
  Billing records retain their sequence, source line and native identity
  without changing branch selection or inventing model attribution and times.

- **Qwen: reconstruct Managed Session committed history.** Enable
  `qwen-managed` (also in `all-connectors`) for journal commit-chain validation,
  verified message and chunk resources, native branch selection, reasoning,
  tool activity, usage and committed titles. Discover consumed resources and
  follow their freshness and exact watch events; preserve complete copied
  runtimes without widening transcript-only copies. Required excluded bodies
  omit the source bundle, optional title failures retain the dialogue, and
  changed or corrupt sources require a retry. Uncommitted tails are ignored.
  Restore physically compacted journals from verified snapshot pages, matching
  the original prefix's commit proof and ownership bytes before continuing its
  digest chain through the newer tail. Retained resources and schema-declared
  tail dependencies remain required, including non-message resources, with
  source discovery and lifecycle checks for the complete bundle. Non-integer
  canonical journal payloads explicitly remain unsupported.

- **Vibe: recover native session metadata.** Read `metadata.json` alongside
  the transcript to restore full session identity, saved titles, workspace,
  lineage, session times and cumulative API counters without assigning
  session totals or model selections to individual messages. Whitelist
  display fields instead of exposing prompt/configuration state. Include
  metadata in discovery, freshness and completion fingerprints, handle
  creation/deletion and exact watch events, and preserve scoped remote copies.
  Missing or malformed optional metadata retains the readable transcript.

- **Grok: ingest unified Build agent-host sessions (#38).** Enable
  `grok-sqlite` (also in `all-connectors`) to read the local
  `agent-host/sessions/<uuid>` SQLite stores. Reconstruct the root's ordered
  model-context messages with bounded, SHA-256-verified blob reads in one
  transaction. Retain replies, reasoning, authored prompts, structured tool and
  skill calls, linked experimental tool output and session metadata. Keep
  generated context distinct from authored text and disclose the potential
  loss of pre-compaction history. Native detection and precise source
  selection cover custom homes, metadata and WAL events, overlapping roots
  and aliases. Exclusions apply to the entire source bundle; corrupt or
  changing sources require a retry after healthy histories stream.

- **OpenClaw: recover retained reset and deletion histories.** Import native
  archived generations with stable identities and archive metadata, including
  optional zstd compression through `openclaw-zstd` (also enabled by
  `openclaw-sqlite`). Keep generations independent of active SQLite session
  ownership and deduplicate plain/compressed representations. Exclude runtime
  trajectories, compaction checkpoints, backups and staging artifacts. Honor
  archive rename freshness, exact file selections, remote identities and
  exclusions; bound raw/decoded reads and reject incomplete or changing sources
  without issuing a completion receipt.

- **ChatGPT: import explicitly selected bulk exports.** An exact
  `conversations.json` can contain a plaintext array of mapping-based or simple
  conversations. Shared native normalization preserves message IDs, voice text
  and tool activity. Provider IDs remain intact; missing IDs use deterministic
  source-qualified fallbacks with collision handling. Bounded, two-pass parsing
  validates the full array before delivery and emits one conversation at a time.
  Resume hooks, freshness, exclusions and one truthful source receipt cover the
  whole export, with regression coverage for cancellation and malformed tails.

### Fixed

- **Cline: validate selected reconstruction inputs through delivery.**
  Capture native transcript and metadata revisions before reading migration
  manifests, and recheck them after every successful consumer callback,
  including the last. Detect same-size replacements, sub-millisecond changes,
  newly created optional metadata and native transcript preference changes.
  Keep exact-file scope, healthy sibling delivery and immediate cancellation.
  Enumerate stores once and pair candidates within session-ID/origin buckets,
  without adding durable source-group or boundary receipts.

- **Copilot: stream native VS Code file sessions and report read failures.**
  Deliver each selected source before reading later histories. Retain failures
  from missing, unreadable or changing JSON/append-log files while streaming
  healthy siblings, with immediate consumer cancellation. Reserve duplicate
  session IDs only after reconstruction and snapshot validation succeed; keep
  generation priority, workspace mappings and intentional format skips.

- **MiniMax Code: retry changes during the final delivery.** Keep the original
  manifest and transcript observations through each consumer callback, then
  recheck both files and the runtime catalog, including previously absent
  sidecars. The only or last session can no longer complete a stale scan.
  Empty projections also check catalog visibility. Healthy sibling sessions
  still stream after source failures; consumer cancellation stops immediately.

- **Amp: surface incomplete directory traversal.** Discovery returns failures
  for unreadable selected subtrees, and scans retain traversal errors while
  streaming healthy sibling threads. Excluded subtrees are pruned and consumer
  cancellation keeps priority over deferred source failures.

- **Pi: preserve image-only prompts and tool results.** Render valid native
  image blocks as bounded placeholders in their original content order, with
  payload-free attachment descriptors in `extra.cass.attachments`. Retain
  single-image sessions, branch/context membership and tool-result identity
  across Pi, OMP and durable model messages. SQLite image references preserve
  their recorded digest and size without loading image blobs. Raw message
  metadata and recorded assistant usage retain their existing semantics.

- **Usage: retain resolved model and provider attribution.** Validate each
  metadata alias before choosing it, so null, structured or blank placeholders
  cannot hide Pi-family branch metadata, Kimi usage attribution or other
  connectors' resolved identities. Preserve valid-value precedence and custom
  providers. OpenCode also recovers nested model identities in both export
  generations and uses its existing `usage` alias when `tokens` is not an
  object; an existing token object remains authoritative.

- **Grok: retry incomplete or changing native source bundles.** Observe the
  database, metadata, WAL and rollback journal from selection through delivery,
  including previously absent sidecars, so replacement or a concurrent commit
  cannot silently complete a scan. Retained metadata with a missing/non-file
  database is an explicit source failure, and healthy sibling histories still
  stream. Bare deleted-sidecar events resolve within their owning session;
  journal updates refresh incremental scans. Reject malformed wire types in
  ordered message references instead of returning a truncated conversation.

- **Grok: preserve native tool results and historical attribution.** Keep
  ordinary JSON result arrays, wrapper objects, scalar values and nested nulls
  intact while removing recognized image, file and audio payloads recursively.
  Native rich-content arrays remain readable text; experimental output keeps
  its existing fallback and deduplication behavior. Retain explicitly recorded
  per-message model/provider identities without applying the session's current
  model to older turns or copying private provider options.

- **OpenCode 2.4: restore split assistant messages (CASS #590).** Load
  `session_part` content in numeric ordinal order for assistant messages whose
  inline content is empty. Keep earlier inline content authoritative, restrict
  part reads to selected messages, and retain text, reasoning, tool results,
  tool-only turns and message-level usage. Token extraction accepts both the
  native `assistant` role and CASS's canonical `agent` role.

- **Copilot CLI: retain native readable reasoning.** Preserve `reasoningText`
  in assistant messages, including reasoning-only and tool-request turns, in
  both JSONL histories and JSON wrappers. Keep native reasoning events in their
  original order and suppress fallback copies only with matching agent, API
  call and readable text. Missing or malformed identities remain independent;
  opaque fields and ephemeral events never become searchable reasoning.

- **Continue: retain selected-source isolation for remote file events.**
  Validate the original provider identity and exact filename before reading a
  copied snapshot, reject malformed or symlinked selections, and keep an exact
  file selection from expanding into a same-named directory. Preserve Windows
  contents-only copies and valid store watcher events. Overlapping roots use
  the most specific source's provenance and workspace mappings consistently
  across discovery, streaming and completion receipts.

- **OpenHands: reconstruct selected remote conversation fragments.** Support
  copied stores, conversations, event directories, exact events and whole-home
  layouts without probing unrelated transport histories. Keep event-only
  imports separate from unselected container metadata, preserve remote IDs and
  the most specific provenance, and union overlapping fragments in numeric
  timeline order. Canonical directory aliases remain one reconstruction, while
  separately identified exact conversations stay distinct.

- **Goose: preserve native tool cycles, reasoning and recorded usage.** Read
  current and legacy native tool-response envelopes, text resources and errors;
  retain call identity while keeping results separate from invocations. Preserve
  native thinking text, per-turn model/provider metadata and usage-only assistant
  rows. Use native SQLite sequence IDs and physical JSONL order for timestamp
  ties. Extract assistant API counters with cache-inclusive input semantics,
  retaining zero and partial counts without multiplying session totals.

- **Prime Agent: ingest exactly the selected remote history.** Read individually
  copied sessions, selected stores/project subtrees and whole-home copies.
  Qualified remote identity prevents fallback into unrelated transport
  histories, including missing, foreign, malformed and symlinked selections.
  Preserve the most specific source's provenance and workspace mappings across
  discovery, streaming and completion receipts.

- **DeepSeek Harness: report retryable source failures.** Preserve underlying
  filesystem errors and report them after healthy siblings stream; detect
  replacement or mutation before reading, delivery and completion. Stop
  immediately on consumer cancellation. Distinguish actual filesystem failures
  and premature EOF from corrupt frames and static incomplete appends, so only
  genuine torn-frame recovery yields a committed prefix without a receipt.

- **Pi durable: reconstruct and certify complete source bundles.** Discover
  active committed `pi.agent` documents, honor their exclusions before reading,
  and refresh history after document-only repairs or exact document/WAL events,
  including deletions. Preserve event scope, provenance and workspace rewrites.
  JSONL completion receipts include required document fingerprints and are
  suppressed for torn/corrupt logs or incomplete document reconstruction.
  Actual source failures are returned after healthy stores stream, while
  consumer cancellation stops immediately. SQLite-enabled builds use the
  streaming fallback because a WAL can appear after an earlier scan, and
  database/WAL/SHM exclusions cover the complete source even before sidecars
  exist. SQLite reads retain their coherent transaction behavior.

- **Claude: preserve readable thinking and JSON snapshot tool results.** Keep
  thinking-only replies and mixed content order while omitting opaque blocks
  from searchable text. Share tool-result normalization between JSONL and JSON,
  retaining call IDs, timestamps and errors without duplicating invocations.
  Preserve flat and wrapped reply model, usage and identity metadata before and
  after compaction, including flat rows with non-object wrapper metadata.

- **Goose and OpenCode: detect relocated platform history stores.** Include
  native application-data directories and OpenCode's native configuration
  directory in installation probes, including redirected Linux XDG locations.
  Preserve existing fallbacks and explicit override precedence. Regression
  cases cover detection-only probes and actual detection-to-ingestion handoff
  for SQLite and JSONL/legacy histories.

- **OpenCode: replay native corrections and preserve migration ownership.**
  Use database/WAL freshness to reconstruct complete 1.x and 2.x histories.
  Inventory native session IDs even when the store is unchanged or a session
  has no messages, preventing stale native and legacy copies from replacing it.
  Namespace ownership by source, retain selected provenance and rewrites, and
  stream one conversation at a time from a coherent transaction. Stop on
  consumer cancellation, deliver healthy stores before returning native read
  failures, and suppress corresponding migration leftovers after a failed read.

- **Cursor: ingest committed SQLite corrections and stream coherent histories.**
  Select database/WAL changes and replay complete old conversations, including
  archived Composer and legacy chats. Stream conversations from one coherent
  snapshot, propagate callback cancellation immediately, and report real database
  or bubble-read failures after healthy stores. Preserve exact DB/WAL events,
  removed-WAL refresh evidence, whole-source exclusions and selected provenance.
  Isolate copied SQLite stores from Agent transcript siblings, retain valid
  home mirrors, and keep equal Composer IDs independent across source origins.

- **Continue, OpenClaw and OpenCode: isolate selected remote stores.**
  Reject unresolved, foreign and symlinked mirror selections without scanning
  transport siblings or unrelated local OpenCode databases. Preserve valid
  home, store, subtree and exact-file copies with their workspace mappings.
  OpenClaw agent/session copies retain their remote agent identity, and exact
  database selections stay separate from neighboring JSONL histories.
  OpenCode legacy discovery and streaming now use the same selected roots.

- **Cline: refresh metadata changes and preserve selected history integrity.**
  Re-read complete native and migrated tasks after legacy metadata-only updates.
  Exact native metadata creation, update and deletion events stay scoped, with
  specific-root provenance and workspace mappings preserved across aliases.
  Detect sources changing during admission/read, report actual read failures
  after healthy delivery, and stop immediately on consumer cancellation.
  Preserve SDK manifest-name collisions, optional metadata and malformed or
  oversized snapshot fallbacks; native UI fallback retains its own mappings.

- **Amp, Clawdbot, Cline, Copilot CLI, Kiro and Muse: isolate remote mirrors.**
  Explicit remote source identities no longer fall back to unrelated container
  histories when the selection is missing, malformed, foreign or symlinked.
  Retain valid store, subtree and whole-home copies, and admit individually
  copied sessions without widening their scope. Preserve copied-file parent
  identities for Cline, Muse and Copilot CLI; keep Cline tasks named `settings`
  isolated and prevent Clawdbot exact-file roots from reading sibling sessions.

- **Devin: ingest changed SQLite histories without losing old-session edits.**
  Select database/WAL changes together, discover and exclude the complete source,
  and stream full conversations from one read transaction. Exact file events and
  overlapping path aliases retain scope and the narrowest provenance. Defer source
  failures until healthy delivery, propagate callback cancellation immediately,
  and replace database-only resume receipts with the conservative streaming fallback.

- **Shelley: replay complete changed histories and stream coherent snapshots.**
  Database/WAL freshness now includes historical text and metadata corrections.
  Emit conversations individually, keep exact DB/WAL selections isolated, and
  enforce exclusions on the whole source before schema admission. Distinguish
  foreign schemas from real read failures, preserve healthy sibling delivery,
  and stop issuing resume receipts that cannot cover a future WAL.

- **Goose: keep native and migrated histories current and isolated.** Read
  complete changed sessions from a coherent database/WAL snapshot and stream
  them individually. Retain native ownership during incremental reconciliation
  within the same origin/store; equal IDs in other profiles or remote sources
  remain independent. Isolate exact DB/WAL/JSONL events, retain origin metadata,
  enforce paired sidecar exclusions, and replace unsafe resume receipts with
  the streaming fallback. Preserve callback cancellation and report real
  selected-source errors after healthy delivery.

- **Codebuff / Freebuff: preserve whole-home SSH mirrors.** Restore native
  histories inside explicitly selected Linux, macOS, Windows and tilde home
  copies while keeping retained basenames and contents-only copies scoped.
  Reject malformed identities and symlinked boundaries without falling back to
  container siblings, retaining the metadata exclusion and freshness contract.

- **Pi and OMP: ingest selected remote session files and preserve profiles.**
  Resolve exact JSONL and subagent copies inside opaque mirror containers,
  preserve native/XDG OMP profile identity, and retain whole-application,
  whole-home and legacy direct-profile histories. Missing, malformed, excluded
  or symlinked selections cannot widen into unrelated histories. Keep the
  earliest provider layout authoritative when project names resemble another
  store, with matching discovery, provenance, rewrites and source callbacks.

- **Codebuff / Freebuff: honor metadata events and exclusions.** Select each
  transcript with its admitted optional run state before parsing. Excluded
  state cannot supply workspace/context estimates or trigger freshness.
  Exact state creation, update and deletion events refresh only their owning
  chat; native project/chat subtrees and aliased overlapping roots retain
  scope, identity and provenance. Use the streaming boundary fallback so
  newly created state cannot be hidden by a transcript-only receipt, while
  preserving deferred transcript errors and immediate callback cancellation.

- **Codex: keep healthy histories moving after rollout read failures.** Source
  open, admission, decoding and snapshot errors no longer prevent later healthy
  sessions from reaching streaming consumers. Failed sources remain private and
  receive no completion receipt; the scan returns the first original error and
  a bounded failure count after healthy delivery. Legacy JSON read failures
  are also reported. Consumer callback errors still stop immediately.

- **Crush: ingest WAL updates and historical corrections.** Discover databases
  with their WAL/SHM sidecars, enforce exclusions on the whole source, and
  replay complete changed histories inside a read transaction. Exact DB/WAL
  events stay scoped; overlapping roots preserve the narrowest provenance.
  Use the conservative boundary fallback instead of stale database-only
  receipts. Report real database failures after healthy delivery while keeping
  unsupported schemas skippable and callback cancellation immediate.

- **OpenClaw and Hermes: report native history read failures.** Stream healthy
  histories before returning selected database errors, including corruption and
  stores removed during traversal. Keep unsupported schemas skippable and
  callback cancellation immediate. OpenClaw also preserves healthy legacy
  transcript delivery before returning a native-store failure.

- **Copilot CLI: preserve native session identity and tool outcomes.** Chronicle
  session IDs and context workspaces no longer lose to envelope event UUIDs or
  stale hints. Tool completions expose detailed results and failures with call
  links and agent-scoped names. Replayed events and invocations are deduplicated;
  native deltas/telemetry do not duplicate durable messages. Shared projection
  preserves legacy JSON wrappers and dotted aliases. Event reads enforce the
  existing source budget while reading, with regression coverage across scan APIs.

- **Pi and OMP: exclude complete SQLite sources and avoid stale resume receipts.**
  Apply database/WAL/SHM exclusions to the whole source, including sidecars that
  have not been created yet. SQLite-enabled builds use the streaming fallback
  so a WAL created after an initial database-only scan cannot be hidden by an
  incomplete completion receipt. JSONL-only builds retain source hooks.

- **Hermes: keep active sessions and historical corrections current.** Select
  changed databases using DB/WAL freshness and reconstruct complete sessions
  in one read transaction, rather than filtering by old session timestamps.
  Share discovery, scoped DB/WAL routing and paired exclusions. Preserve
  callback cancellation and workspace provenance, and use the conservative
  streaming boundary fallback for WALs created after indexing.

- **OpenClaw: ingest committed WAL changes and preserve native ownership.**
  Native databases and WALs share source discovery, freshness and exclusions.
  Exact DB/WAL events remain scoped even after removal, and unchanged native
  sessions still own their migrated JSONL copies during incremental scans.
  SQLite-enabled builds use the streaming boundary fallback instead of
  incomplete database-only receipts; JSONL-only builds retain source hooks.

- **Pi and OMP: keep exact source events scoped and share OMP detection roots.**
  Exact session files no longer expand into sibling histories or the context's
  unrelated data directory. Native override directories retain their scope,
  provenance, workspace mappings and profile metadata. OMP detection now uses
  the scanner's profile resolver, including the default-profile agent-home
  override and the existing default XDG archive location.

- **JSONL: enforce read budgets before unbounded line allocation.** The shared
  reader bounds each physical line while preserving large finite histories made
  of smaller records. Explicit source budgets enforce existing caps in VS Code
  Copilot, Cursor, Gemini, Goose and Pi-family readers, including bytes skipped
  as invalid UTF-8. Overflow is terminal, discards partial histories and prevents
  completion receipts; Antigravity retains its existing bounded oversize policy.

- **Workspace attribution: keep cached and direct rewrites consistent.** The
  prefix trie now uses the literal `PathMapping` contract, distinguishes
  absolute/relative/drive-relative/UNC paths, preserves the unmatched suffix,
  and keeps the first applicable rule for equal prefixes. Direct edits to the
  public mapping list no longer reuse a stale cached rule. Original workspace
  provenance remains available in `metadata.cass.workspace_original`.

- **ChatGPT: replay exact native sources without duplicate conversations.**
  Exact plaintext and encrypted file roots preserve their storage version,
  exclusions and source receipts. Canonical ownership deduplicates overlapping
  app, profile and exact-file roots while retaining the narrowest provenance.
  Missing native sources remain scoped. Binary reads enforce the existing
  100 MiB limit before decryption instead of checking an unbounded buffer.

- **Grok: select complete source sets for file events and incremental scans.**
  Exact transcript, summary and group workspace events, including deletion,
  refresh only their owning sessions. Discovery and parsing share exclusions
  for fallback history and metadata, while absent optional files no longer
  force unchanged sessions to reparse. Canonical ownership and copied-scope
  workspace metadata preserve remote provenance. Failed selected transcript
  reads are reported after healthy streaming, with immediate callback-error
  precedence. Grok uses the conservative streaming boundary fallback.

- **Kiro: refresh session metadata and enforce its exclusions.** Exact JSON
  metadata events, including deletion, select only their matching transcript.
  Metadata-only changes participate in discovery and incremental scans;
  excluded metadata cannot influence titles, workspaces or model attribution.
  Canonical source ownership preserves narrow scopes across directory aliases.
  Kiro uses the streaming boundary fallback so later metadata creation cannot
  be hidden by an unchanged transcript receipt.

- **Kimi: replay metadata events without widening session scope.** Discovery
  and scanning now share one source selection. State-only changes and exact
  state-file creation/deletion events refresh their owning histories, including
  shared modern-agent metadata. Exclusions apply before metadata reads, exact
  transcript roots stay narrow, and explicit roots do not import the context's
  unrelated data directory. Canonical source ownership preserves provenance and
  workspace mappings; qualified mirror metadata remains inside copied scope.
  Metadata events skip nested symlinked transcripts and agent directories just
  as ordinary directory scans do.
  Kimi uses the conservative streaming boundary fallback because existing
  receipts cannot represent state files created after indexing.

- **Factory and OpenHands: replay native file events without stale resume skips.**
  Factory now admits exact transcript/settings roots, refreshes settings-only
  changes and deletion events, honors settings exclusions during parsing, and
  keeps explicit roots isolated. OpenHands admits event, events-directory and
  metadata roots; tracks directory membership changes; selects each event set
  once; and reports selected-event I/O failures after streaming healthy sessions.
  Both connectors use the conservative streaming boundary fallback because the
  existing receipt cannot represent a metadata/event file created later.

- **Antigravity: retain tool-only turns and per-step API usage (#37).** Integrate
  [LPFchan's contributor fix](https://github.com/LPFchan/franken_agent_detection/commit/6ed8a2f4ba88475c8c197f8bf7303697620c3803):
  planner responses retain structured tool calls, model IDs, and token counts
  even without text; checkpoints retain compaction usage. The public
  `extract_antigravity_tokens` helper and agent dispatcher preserve uncached
  input, output, cache reads/writes, and reasoning counts independently,
  including explicit zeroes and partial usage. Existing tool counts and skill
  normalization remain intact.
- **Antigravity: restore conversation metadata.** Titles come from annotation
  protobuf text (including escaped UTF-8), then the summary database, then the
  transcript. With a SQLite feature enabled, the read-only summary lookup also
  restores workspaces and parent IDs; an initial system message supplies the
  parent fallback. Annotation, summary, and WAL sources participate in
  discovery and incremental freshness while honoring exclusions. The connector
  uses the conservative streaming fallback for source boundaries so a newly
  created metadata file cannot be hidden by an unchanged transcript receipt.
  The integration uses the current FrankenSQLite bridge, tolerates nullable
  metadata, and preserves remote file-URI authorities.

## [0.4.1] -- 2026-11-21

### Fixed

- **Codebuff / Freebuff: relocated stores are detected and scanned.** Both
  published CLIs resolve their config root through `FREEBUFF_CONFIG_DIR` when it
  is set (`cli/src/utils/config-dir.ts`), replacing `~/.config/manicode`.
  Detection and `CodebuffConnector` default scans ignored it, so a relocated
  history was reported as not installed and never read. Both now use
  `<FREEBUFF_CONFIG_DIR>/projects`. An explicit `CASS_CODEBUFF_DATA_ROOT` still
  takes precedence, a configured but missing directory does not fall back to
  the default store, and relative or blank values are ignored because the CLI
  refuses them. Covered by a unit test, a feature-independent detection probe
  (`tests/custom_root_probes.rs`) and an end-to-end child-process scan
  (`tests/codebuff_config_dir.rs`). This does not add a separate `freebuff`
  slug: the chat files still carry no product marker (GH #21).

### Added

- `tests/perf_sqlite_scan.rs`: an ignored release-mode harness timing an
  OpenCode SQLite store scan, alongside the existing Codex scan harness, for
  dependency A/B comparisons.

## [0.4.0] -- 2026-11-21

### Breaking Changes

- **`CodexConnector` struct layout (`CASS #560`, [`83a0386`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/83a03860b2f7076d0bcb059d8234e080f52e18f6)):**
  changed `CodexConnector` from a public unit struct (`pub struct CodexConnector;`)
  to a struct carrying a private optional recovery policy field. Callers that
  previously constructed `CodexConnector` with unit-struct literal syntax should
  switch to `CodexConnector::new()` or `CodexConnector::default()`.
- **SQLite / async runtime dependency lockstep ([`933f779`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/933f779)):**
  upgraded optional `frankensqlite` (`fsqlite`) from `0.4.1` to `0.5.1` and
  `asupersync` from `0.5.0` to `0.6.2` in lockstep (matching `fsqlite 0.5.1`'s
  `asupersync ^0.6.2` dependency so ambient runtime context and type identity
  remain unified with zero duplicate `asupersync` copies).

### Added

- **Host-approved Codex abandoned-tail recovery (`CASS #560`, [`830d972`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/830d9720d71372a2002a42d10431f2d75a0b16d0), [`83a0386`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/83a03860b2f7076d0bcb059d8234e080f52e18f6)):**
  added `CodexConnector::with_incomplete_tail_recovery(fn(&Path) -> bool)` to
  allow host-approved recovery of complete messages preceding an unterminated
  final JSONL record in inactive plain Codex rollouts while preserving the strict
  default, compressed-input rejection, byte budgets, UTF-8/I/O failures, and
  final source snapshot checks.
- **Public bounded torn-prefix JSONL recovery module (`CASS #553`, [`2437e71`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/2437e719dee7770de93eeb7931342bfa8b404e92), [`1aa12c7`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/1aa12c75d2b6196eafc441fa1a58fad0b9ab9cc1)):**
  exposed `connectors::jsonl` publicly (`pub mod jsonl`) with bounded torn-prefix
  suffix recovery (`recover_jsonl_suffix`, `parse_jsonl_line`) and wired it across
  Pi/OMP, Codex, and Claude Code ingestion so complete records appended after
  damaged line prefixes are recovered with exact physical line coordinates and
  discarded-byte accounting while intact-line parsing remains allocation-free.

### Fixed

- **Database-backed virtual session exclusion resolution (`CASS #554`, [`c638a1d`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/c638a1d086b8cabbe0990a1011b0517a5895563b), [`7bb83aa`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/7bb83aa155ea2152230de17b00ad47b43ac206de)):**
  resolved virtual conversation source paths beneath database files (such as
  `opencode.db/<session-id>`) through their backing file when checking
  `CASS_EXCLUDE_PATHS`. Unrelated exclusions no longer suppress database-backed
  sessions, database and parent-directory exclusions follow symlinks, and
  malformed policy entries or unresolvable sources continue to fail closed.
  Also closed a macOS/BSD `libc::realpath` bypass where `<file-symlink>/..`
  could pop the backing file off before `resolve_existing_ancestor` checked file
  ancestors, and canonicalized `TempDir` test roots for macOS `/var` -> `/private/var`
  parity.
- **ChatGPT voice transcript indexing and stable message identity (`CASS #552`, [`55c7c70`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/55c7c703d1ae4f03aa2dcf2a2e283f3c346f9c06), [`c405a93`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/c405a930355ec659b1a41bfdb92f5a68dfffd271)):**
  indexed `audio_transcription` parts in original part order alongside plain
  strings while ignoring media asset pointers and malformed values, and exported
  `chatgpt_message_id` from the provider message ID (falling back to the mapping
  node key) so archive consumers can reconcile snapshots even when message
  positions shift.
- **OpenClaw selected-file scope, native history reconciliation, and per-store migration isolation (`CASS #350/#543`, [`fd38acf`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fd38acf24043792730b6cf4ead1ca182fc4ff69d), [`79991cf`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/79991cf0553eade0139fa463ee3f28ca33d64bde), [`fe90ef3`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fe90ef344a185e86bf15eaffead2e5a7c51f64fe)):**
  kept explicit JSONL selections scoped to the selected file through discovery
  and streaming admission, reconciled complete historical sessions in changed
  native SQLite stores using source freshness rather than provider event time,
  and isolated native-over-legacy migration suppression to each canonical
  physical agent directory.
- **Strict Clippy, rustdoc, rustfmt, and non-`devin` feature-slice test alignment ([`2734ca4`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/2734ca4)):**
  resolved pedantic/nursery Clippy findings and formatting drift in `jsonl.rs`,
  `openclaw.rs`, and `pi_wire.rs`; fixed broken/private/HTML-tag rustdoc links
  in `lib.rs`, `copilot.rs`, and `openclaw.rs` under `RUSTDOCFLAGS="-D warnings"`;
  and aligned `tests/exclusion_policy_errors.rs` so non-SQLite feature slices
  assert detection-only `DevinConnector` streaming behavior accurately while
  keeping fail-closed exclusion checks enforced.
- **Security audit & verified toolchain matrix:**
  refreshed lockfile dependencies (`ctutils 0.4.8` resolving `RUSTSEC-2026-0385`,
  zero `cargo audit` vulnerabilities) and empirically verified `rust-version = "1.85"`
  for detection-only (`--no-default-features`), Rust `1.88.0` for non-SQLite
  connector slices, and Rust `1.99.1` stable + `nightly-2026-08-31` for
  `--all-features` (related to `#34`).

## [0.3.11] -- 2026-11-03

### Added

- **Public `canonical_connector_slug`, alias-aware `PathMapping` / `ScanRoot` agent-scoped workspace rewrites, and 34-connector emitted-slug conformance (`franken_agent_detection-kj8`, `franken_agent_detection-ztf`, `franken_agent_detection-jx2`):**
  exposed `canonical_connector_slug` at the crate root in `src/lib.rs` (handling case/whitespace
  normalization, qualified `openclaw/<agent>` slugs, and `copilot_vscode`, `copilot-vscode`,
  `github_copilot`, `continue_dev`, `oh_my_pi`, `pi_mono`, and `pi-mono` aliases), wired canonical
  alias resolution into `extract_tokens_for_agent` (`src/connectors/token_extraction.rs`) and
  `agent_name_matches_filter` (`src/types.rs`) so `PathMapping::applies_to_agent`,
  `PathTrie::lookup`, and `ScanRoot::apply_workspace_rewrite` match across canonical aliases
  (`"claude"` <-> `"claude_code"`, `"github-copilot"` <-> `"copilot"` <-> `"copilot_vscode"`,
  `"openclaw"` <-> `"openclaw/<agent>"`, `"codebuff"` <-> `"freebuff"` / `"manicode"`) while
  preserving sub-agent specificity when `allowed` contains `'/'`, added `ScanRoot::with_agent_rewrite`
  and `ScanRoot::with_mapping` builder methods in `src/connectors/scan.rs`, and extended
  `all_compiled_connectors_produce_schema_conformant_conversations` to verify emitted `agent_slug`
  registry resolution and agent-scoped workspace rewrites across all 34 compiled connectors.
- **Qualified `openclaw/<agent>` token extraction, Kimi/DeepSeek model attribution, and end-to-end conformance (`franken_agent_detection-sih`, `franken_agent_detection-eo6`, `franken_agent_detection-d4i`):**
  fixed `extract_tokens_for_agent` in `src/connectors/token_extraction.rs` to match qualified
  `openclaw/<agent>` slugs (such as `"openclaw/main"`) emitted by `OpenClawConnector` alongside
  literal `"openclaw"`, propagated `model` and `cass.tool_call_count` metadata in `KimiConnector`
  (`llm.request`, `usage.record`, `tool.call`, and legacy `ToolCall`) and extracted `model_name`
  and `provider` in the `"kimi"` arm of `extract_tokens_for_agent`, extended `normalize_model` to
  recognize Moonshot (`kimi`/`moonshot` -> `provider: "moonshot"`) and DeepSeek (`deepseek` ->
  `provider: "deepseek"`), and added end-to-end tool/skill `NormalizedInvocation` and token
  extraction conformance tests across `openclaw/main`, `kimi`, and `aider`.
- **Crate-root public API re-exports, Aider and Grok Bot model/invocation extraction, and 34-connector token conformance gate (`franken_agent_detection-08h`, `franken_agent_detection-3zd`, `franken_agent_detection-u80`):**
  re-exported `MuseConnector`, `ScanProgressTick`, `unwrap_skill_invocations`, and
  `percent_decode_utf8` at the crate root (and `ScanProgressTick` in `src/connectors/mod.rs`),
  extended `unwrap_skill_invocations` to unwrap `Skill` and `use_skill` wrappers alongside `skill`
  and `load_skill`, enhanced `AiderConnector` to parse `Main model:` / `Models:` preamble lines,
  `#### ` prompt headings, and slash-command `NormalizedInvocation` records (`/run`, `/test`,
  `/git`, `/lint`, `/web`, `/skill`) with `cass.tool_call_count`, enhanced `GrokBotConnector` to
  extract `model` and `tool_calls` `NormalizedInvocation` records with `cass.tool_call_count` while
  preserving its chat-only allowlist invariants, and extended
  `all_compiled_connectors_produce_schema_conformant_conversations` to validate
  `extract_tokens_for_agent` across all 34 compiled connectors.
- **34-connector `extract_tokens_for_agent` tool-call/model/provider parity and `unwrap_skill_invocations` (`franken_agent_detection-woj`):**
  wired `cass.tool_call_count`, `tool_call_count` / `has_tool_calls` extraction in
  `extract_tokens_for_agent`, and `unwrap_skill_invocations` across all 34 connectors
  (`claude_code`, `cline`, `amp`, `codex`, `gemini`, `kimi`, `prime_agent`, `openclaw`,
  `antigravity`, `grok`, `vibe`, `clawdbot`, `codebuff`, `factory`, `copilot_cli`, `goose`,
  `hermes`, `devin`, `kiro`, `muse`, `openhands`, `qwen`, `continue_dev`, `shelley`, `pi_wire`,
  `pi_durable`, `aider`, and `grok_bot`), and extended `normalize_model` to recognize Mistral
  (`mistral`, `codestral`, `devstral`, `pixtral`, `ministral`) and xAI (`grok`) model prefixes.
- **OpenCode 1.x and 2.x API token usage, Aider and Grok Bot invocation/model extraction, and 32-connector invocation conformance (`franken_agent_detection-td3`):**
  preserved `modelID`, `providerID`, `tokens` (`input`, `output`, `reasoning`, `cache.read`,
  `cache.write`), and `cass.tool_call_count` on `NormalizedMessage.extra` across OpenCode 1.x
  SQLite (`load_sqlite_messages_by_session`), 1.x flat-file JSON (`load_messages_with_exclusions`),
  and 2.x SQLite (`load_sqlite_v2_messages_by_session`), added `extract_opencode_tokens` in
  `src/connectors/token_extraction.rs` with zero-initialized fallback to content estimation,
  wired structured `NormalizedInvocation` and model/`cass.tool_call_count` extraction into
  `aider` and `grok_bot`, and expanded the conformance test suite to enforce structured
  invocation extraction across 32 tool-bearing connectors.
- **Per-message model, provider, and tool-call attribution across `devin`, `hermes`, `goose`, `kiro`, `muse`, `openhands`, `chatgpt`, `crush`, and `token_extraction` (`franken_agent_detection-ah1`):**
  propagated session/message model, provider, and `cass.tool_call_count` metadata onto assistant
  `NormalizedMessage` records across `devin`, `hermes`, `goose` (SQLite and JSONL), `kiro`, `muse`,
  `openhands`, and `crush`, and extended `extract_tokens_for_agent` to cover `kiro`, `muse`,
  `openhands`, `copilot_vscode`, and `claude`, plus `/metadata/model_slug` (`chatgpt`),
  `/data/model` and `/payload/model` (`copilot_cli`), and `/modelInfo/modelName` (`cursor`).
- **Structured `NormalizedInvocation` extraction across `cursor` bubbles, `chatgpt`, and `copilot` (`franken_agent_detection-4j9`):**
  wired structured tool and skill invocation extraction (plus `unwrap_skill_invocations`) into
  `cursor` Composer bubbles (`toolFormerData`, `toolCalls`/`tool_calls`, and array `content`
  blocks), `chatgpt` (`tool_calls`, `metadata.invoked_plugin`, `recipient != "all"` tool turns, and
  `content` blocks), and `copilot` (`toolCalls`/`tool_calls` and `toolInvocationSerialized`
  response parts).
- **34-connector real-fixture discovery, streaming callback, and source-boundary conformance (`franken_agent_detection-1b3`):**
  extended `checked_in_fixture_stores_produce_schema_conformant_conversations` and
  `all_compiled_connectors_produce_schema_conformant_conversations` in
  `src/connectors/conformance_tests.rs` to verify against populated fixtures that every
  connector's `discover_source_files(&ctx)` returns non-empty valid `DiscoveredSourceFile`
  records with matching `provider_slug` and covers every emitted conversation's `source_path`,
  that `supports_streaming_scan() == true` and `scan_with_callback(&ctx)` produces
  conversations identical to `scan(&ctx)` across all 34 connectors, and that all 29
  `supports_source_boundaries() == true` connectors emit matching conversations and valid
  `SourceCompletion` events while honoring `should_scan_source == false`.
- **Structured `NormalizedInvocation` extraction across `copilot_cli`, `opencode`, `crush`, and `clawdbot` (`franken_agent_detection-h40`):**
  wired structured tool and skill invocation extraction (plus `unwrap_skill_invocations`) into
  `copilot_cli` (Chronicle `toolRequests`, `tool_calls`, and `content`/`message` `tool_use`
  blocks), `opencode` (1.x `PartInfo` / `SqlitePartData` tool parts and 2.x `session_message`
  `assistant` tool items, `skill` rows, and `shell` rows), `crush` (`tool_call` / `tool_use` /
  `tool` parts), and `clawdbot` (`content` `tool_use` blocks and OpenAI-style `tool_calls`),
  preserving tool-call-only assistant turns that were previously dropped when text was empty.
- **100% 34-connector `ScanRoot::apply_workspace_rewrite` and `ScanContext::progress_tick` (`franken_agent_detection-14u`, `franken_agent_detection-kds`, `franken_agent_detection-f9a`):**
  added `ScanContext::tick(&self)` and `ScanContext::apply_workspace_rewrite_for_path` in
  `src/connectors/scan.rs` and wired both across all remaining connectors so 100% of all 34
  connectors honor `ScanRoot::with_rewrite(from, to)` (updating `conv.workspace` and recording
  `metadata.cass.workspace_original`) and invoke `ctx.progress_tick` (`cass#373 Variant A`
  stall-watchdog liveness) during scans; enforced both invariants across all 34 connectors in
  `all_compiled_connectors_produce_schema_conformant_conversations`.
- **100% 34-connector `CASS_EXCLUDE_PATHS` enforcement (`franken_agent_detection-uji`):**
  wired `excluded_scan_paths_from_env()` pre-parse validation and `path_is_excluded()`
  filtering across all remaining connectors (`aider`, `amp`, `chatgpt`, `cline`, `copilot`,
  `copilot_vscode`, `copilot_cli`, `crush`, `cursor`, `devin`, `gemini`, `goose`, `grok_bot`,
  `hermes`, `opencode`, `openhands`, and `shelley`), achieving 100% 34-connector coverage
  across `discover_source_files()`, `scan()`, `scan_with_callback()`, and
  `scan_with_source_boundaries()`.
- **100% 34-connector streaming scan and 29-connector per-source boundary hooks (`franken_agent_detection-xzo`, `franken_agent_detection-v03`):**
  implemented `supports_streaming_scan() -> true` and `scan_with_callback()` across all
  remaining connectors (`aider`, `amp`, `chatgpt`, `cline`, `copilot`, `copilot_vscode`,
  `copilot_cli`, `crush`, `cursor`, `devin`, `goose`, `hermes`, and `opencode`), and
  implemented `supports_source_boundaries() -> true` and `scan_with_source_boundaries()`
  with `SourceScanHooks` (`should_scan_source` and `on_source_complete`) for `aider`, `amp`,
  `chatgpt`, `copilot_cli`, `crush`, `devin`, `goose`, `hermes`, and `openhands`.
- **30-provider `ScanRoot::mirrored_store` remote mirror discovery (`franken_agent_detection-e33`):**
  wired `ScanRoot::mirrored_store` and `strict_layout` rules into 15 additional store-based
  connectors (`clawdbot`, `openclaw`, `openhands`, `copilot_cli`, `goose`, `codebuff`,
  `antigravity`, `opencode`, `amp`, `crush`, `devin`, `hermes`, `shelley`, `cline`, and
  `copilot`), bringing `ScanRoot::mirrored_store` coverage to all 30 store-based connectors
  and verifying multi-depth remote mirror discovery and scanning across 25 providers in
  `remote_mirrors_discover_and_scan_provider_stores`.
- **OpenClaw API token extraction and broader model/provider extraction (`franken_agent_detection-cng`):**
  wired `openclaw` into the Pi-format token extractor in `extract_tokens_for_agent` so
  OpenClaw assistant messages (`extra.message.usage`, `extra.message.model`,
  `extra.message.provider`, and `toolCall` content blocks) emit full `TokenDataSource::Api`
  token counts, model, provider, and tool call counts; extended model/provider extraction to
  cover `grok`, `goose`, `vibe`, `clawdbot`, `codebuff`, `copilot_cli`, `hermes`, `devin`,
  and `chatgpt`.

- **Continue connector (`continue`, [`b1caca2`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/b1caca2)):**
  reads Continue IDE and CLI session snapshots from `~/.continue/sessions/<sessionId>.json`
  and `CONTINUE_GLOBAL_DIR/sessions`. Preserves ordered text, reasoning, tool calls, tool
  results (preferring IDE tool rows over duplicate `toolCallStates.output`), message IDs,
  structured tool arguments up to 64 KiB, and per-assistant usage while skipping editor
  state, prompt logs, retrieved context, and binary attachments.
- **Cline SDK sessions and usage (`cline`, [`528bf5b`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/528bf5b)):**
  reads version-1 Cline SDK stores at `~/.cline/data/sessions/<id>/<id>.messages.json`
  with `<id>.json` manifests (`CLINE_SESSION_DATA_DIR`, `CLINE_DATA_DIR/sessions`,
  `CLINE_DIR/data/sessions`). Splices resumed SDK turns onto original Cline UI history when
  both are in scope without double-counting copied pre-resume usage, and separates valid
  cache read/write buckets from `inputTokens`.
- **Qwen Code subagent transcripts (`qwen`, [`b1caca2`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/b1caca2)):**
  ingests `projects/<project>/subagents/<parentSessionId>/agent-<agentId>.jsonl` with
  optional `.meta.json` sidecars (1 MiB cap), escaped JSON tuple `(parentSessionId, agentId)`
  external IDs, and deduplicated per-round usage.
- **Native token extraction for VS Code Copilot, Amp, and Crush:**
  extracts VS Code Copilot turn-level `output_tokens` and `cass.model_totals`
  ([`528bf5b`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/528bf5b)),
  Amp per-assistant 4-bucket usage (`inputTokens`, `outputTokens`,
  `cacheCreationInputTokens`, `cacheReadInputTokens`,
  [`b1caca2`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/b1caca2)),
  and Crush per-message model/provider metadata alongside session-level usage.
- **Expanded `supports_source_boundaries()` and streaming scan across 11 additional connectors:**
  Kiro, Grok, Muse, Factory, Prime Agent, Vibe, Kimi, Clawdbot, Antigravity,
  Codebuff, and OpenClaw now implement `supports_streaming_scan()`,
  `supports_source_boundaries()`, and `scan_with_source_boundaries()` with pre-parse
  `should_scan_source` and post-delivery `on_source_complete` lifecycle hooks.
- **Metamorphic and 34-connector schema conformance suites (`conformance_tests.rs`):**
  added Law 1 (Detection-Discovery-Scan Monotonicity), Law 2 (Remote Mirror Equivalence
  and Containment), Law 3 (`JsonlLines` Single-Fault Halting), and
  `all_compiled_connectors_produce_schema_conformant_conversations` covering all 34
  registered connector factories.

### Fixed

- **Codex `progress_tick` ordering for oversized rollout admission and snapshot integrity (`franken_agent_detection-88y`):**
  removed the pre-open `ctx.tick()` before `RolloutReader::open` in `CodexConnector` (relying on
  `RolloutReader::open` passing `ctx.progress_tick` into `Records::next_record()` after
  `admit_rollout_len` and `file.metadata()` snapshot capture) and placed `ctx.tick()` after
  `read_capped(&file)` on the legacy `.json` rollout branch.
- **Shelley 0-based `sequence_id` conformance and `--all-features` Clippy cleanliness (`franken_agent_detection-da4`):**
  aligned Shelley's conformance test fixture with real Shelley 0-based `sequence_id`
  ordering and resolved all `--all-features --all-targets` Clippy `-D warnings` lints.
- **`JsonlLines` mid-read I/O safety and 100% `read_capped` enforcement (`franken_agent_detection-s85`, `franken_agent_detection-hvi`):**
  wired `JsonlLines` and `open_capped_reader` into `goose`, `antigravity`, `cursor`,
  `copilot_cli`, `pi_wire` (`pi_agent` and `omp`), and `copilot_vscode` (`NativeFormat::AppendLog`)
  JSONL parsers so corrupt UTF-8 lines (`0xFF`) are skipped while mid-stream I/O errors discard
  incomplete transcripts cleanly, and replaced all remaining unbounded `fs::read_to_string`
  sidecar/JSON reads (`openhands`, `kimi`, `kiro`, `factory`, `grok`, `qwen`, `copilot_vscode`)
  with `read_capped`.
- **Preserved `metadata.cass.workspace_original` in `ScanRoot::apply_workspace_rewrite` (`franken_agent_detection-7uj`):**
  added `ScanRoot::apply_workspace_rewrite(&self, conv: &mut NormalizedConversation)` in
  `src/connectors/scan.rs` and wired it into `cursor` (both SQLite Composer and Agent
  transcripts), `continue_dev`, `openhands`, and `copilot` so connector-side workspace
  rewrites record the pre-rewrite path in `metadata.cass.workspace_original` for downstream
  CASS indexing.

- **Remote mirror store discovery (`ScanRoot::with_mirrored_source_path`, CASS #520,
  [`b0cabe3`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/b0cabe3)..[`b67dad4`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/b67dad4)):**
  discovers provider stores inside remote mirrors that retain either the configured
  source basename (`<container>/<leaf>`) or trailing-slash rsync contents copies across
  Factory, Cursor, Gemini, Vibe, Prime Agent, Kiro, Pi Agent, Oh My Pi, Kimi, Qwen,
  Grok, Muse, Continue, Claude Code, and Codex. Enforces symlink-free containment within
  the mirror container and scopes explicit remote roots to `ctx.scan_roots`.
- **Pre-parse `CASS_EXCLUDE_PATHS` enforcement across 18 providers:**
  extended pre-parse `excluded_scan_paths_from_env()` validation and `path_is_excluded()`
  filtering across Continue, Kiro, Grok, Muse, Factory, Qwen, Prime Agent, Vibe, Kimi,
  Clawdbot, Antigravity, Codebuff, and OpenClaw (joining Claude Code, Codex, Pi Agent,
  Oh My Pi, and Pi Durable), verified in `tests/exclusion_policy_errors.rs`.
- **Vibe native reasoning and tool-only turns (`vibe`, [`5198eb5`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/5198eb5)):**
  retains assistant turns containing only `reasoning_content` or `tool_calls`, exposing
  structured JSON arguments up to 64 KiB via `invocations`.
- **Kiro 2.3 `KIRO_HOME` and mid-read I/O error discard (`kiro`, `clawdbot`, `vibe`, `openclaw`):**
  supports `KIRO_HOME/sessions/cli` and discards transcripts on mid-read I/O errors across
  Kiro, Clawdbot, Vibe, and OpenClaw (`parse_session_reader` fault-injection tests).
- **Pi / Oh My Pi detection and scanner env override symmetry:**
  `detect_installed_agents` and `OmpConnector`/`PiAgentConnector` now honor the same
  precedence and whitespace trimming for `CASS_OMP_DATA_ROOT`, `OMP_SESSION_DIR`,
  `OMP_Coding_AGENT_DIR`, `PI_CODING_AGENT_DIR`, `PI_CODING_AGENT_SESSION_DIR`,
  `PI_SESSIONS_DIR`, and `PI_CONFIG_DIR`.
- **CI and Release toolchain alignment (GH #34):**
  aligned `.github/workflows/ci.yml` and `.github/workflows/release.yml` to honor
  `rust-toolchain.toml` (`nightly-2026-08-31`) with `--locked` feature-slice checks.

## [0.3.10] -- 2026-10-11

Published from `main` (0.3.9 plus this change).

### Added

- **`connectors::sqlite_sync::shutdown_driver()`.** The SQLite connectors
  drive the engine on a runtime cached per thread. On Windows the main
  thread's thread-local destructors run during process exit, after the OS has
  terminated every other thread, so a runtime still cached then cannot join
  its blocking-pool threads: the process panicked ("threads should not
  terminate unexpectedly") and aborted with 0xC0000409 after its work had
  succeeded. cass `export` of an OpenCode SQLite session hit this every time
  (cass GH #519). Call `shutdown_driver()` on a thread that used a SQLite
  connector, after its connections are dropped, before the thread or the
  process ends. A later call builds a new runtime.

### Fixed

- **OpenCode:** when a SQLite store cannot be read, the warning now carries
  the whole error chain. Only the outer context ("failed to query OpenCode
  sessions from session") was logged, which hid the cause of exports failing
  while OpenCode was writing (cass GH #519).

## [0.3.9] -- 2026-10-11

Published from `main` (16 commits since 0.3.8, plus the `dirs` 7 update).

### Added

- **Qwen Code native JSONL sessions:** UUID-named
  `projects/<project>/chats/<uuid>.jsonl` sessions (and `chats/archive/`) are
  discovered alongside the legacy `session-*.json` files. The active parent
  chain is rebuilt, same-UUID content fragments are merged and keep their
  latest usage, and user text, thoughts, tool calls and results, custom titles
  and usage-only assistant turns are kept. Detection and scanning both follow
  `QWEN_RUNTIME_DIR`, then `QWEN_HOME`, then `~/.qwen`. The connector now
  streams, and token extraction reads Qwen's recorded usage.
- **Cline native task directories:** `tasks/<taskId>` UI and API histories are
  read as well as the legacy layouts. Native `ask`/`say` rows get
  `user`/`assistant`/`tool` roles (the raw subtype is kept). Recorded input,
  output, cache-write and cache-read counts are extracted; finish rows no
  longer repeat a request's usage.
- **Recorded token usage for Gemini and Kimi:** `extract_tokens_for_agent`
  returns the counts these tools record (Gemini's native token components,
  Kimi's `usage.record`) instead of estimating from text.
- `connectors::pi_wire::try_discover_sources`: like `discover_sources`, but
  returns an invalid exclusion policy as an error.

### Fixed

- **Claude Code: compacted messages keep reply identity
  ([#35](https://github.com/Dicklesworthstone/franken_agent_detection/issues/35)):**
  in sessions of 32 MiB or more, `message.id` and `requestId` are kept as
  `extra.cass.message_id` and `extra.cass.request_id`, so hosts can count a
  reply's repeated per-block usage once. Based on LPFchan's patch.
- **Exclusions
  ([#29](https://github.com/Dicklesworthstone/franken_agent_detection/issues/29),
  [#30](https://github.com/Dicklesworthstone/franken_agent_detection/issues/30)):**
  an exact Codex `CASS_EXCLUDE_PATHS` entry now covers both the plain
  `.jsonl` and the compressed `.jsonl.zst` form of a rollout. An invalid
  policy (non-Unicode, an entry that cannot be resolved, or a relative entry
  with no usable working directory) is now an error from Claude Code, Codex
  and Pi-family discovery and scans, raised before any source is read; it
  used to mean "no exclusions". `pi_wire::discover_sources` and
  `PiDurableConnector::store_diagnostics` fail closed (they log and return
  nothing). Pi Durable no longer opens an excluded explicit store to detect
  its format.
- **Read failures
  ([#33](https://github.com/Dicklesworthstone/franken_agent_detection/issues/33)):**
  a shared line reader skips invalid UTF-8 one record at a time and returns an
  I/O error once instead of retrying the read. Claude Code, Factory, Kimi,
  Muse, Clawdbot, Vibe, OpenClaw, Grok, Prime and Gemini drop a transcript
  that fails mid-read instead of emitting its prefix as a complete session.
  Claude Code streaming carries on with healthy sources and returns the first
  error, with a failure count, at the end; the collecting `scan()` stays
  all-or-error.
- **Detection follows each scanner's precedence
  ([#31](https://github.com/Dicklesworthstone/franken_agent_detection/issues/31),
  [#32](https://github.com/Dicklesworthstone/franken_agent_detection/issues/32)):**
  `PI_SESSIONS_DIR` alone now adds to the default Pi history instead of
  hiding it. Detection honors `GEMINI_HOME`, `OPENCODE_STORAGE_ROOT` /
  `OPENCODE_SQLITE_DB`, `HERMES_HOME` / `HERMES_SQLITE_DB`, `CRUSH_SQLITE_DB`,
  `GOOSE_SQLITE_DB` (even when `GOOSE_PATH_ROOT` names a missing directory)
  and `CASS_CURSOR_PROJECTS_ROOT`.
- **Gemini:** JSONL histories are replayed the way Gemini CLI writes them. A
  re-appended message ID replaces the earlier version in place, so replies and
  their usage are no longer duplicated; patches, removals, rewinds and
  checkpoints are applied. Assistant turns that hold only thoughts or tool
  calls are kept: their text includes `[Thinking]`, `[Tool: ...]` and
  `[Tool result: ...]`, and their tool calls are invocations.
- **Aider:** a supplied `.aider.chat.history.md` stays scoped to its own
  source. cass state directories are recognized by whole name, so paths such
  as `cassette` are no longer redirected.
- **Copilot:** `copilot` / `github-copilot` own the VS Code histories and
  `copilot_cli` owns the CLI histories, the same way in detection, discovery
  and scans. CLI sessions are no longer also emitted under `copilot`, and the
  `github-copilot` probe list no longer includes `~/.config/gh-copilot` or the
  `~/.copilot/*session-state` directories.

### Changed

- **Re-indexing:** hosts that already indexed Gemini, Cline or Copilot CLI
  sessions get different output for the same files (collapsed Gemini message
  versions and the new thought and tool text, Cline roles, Copilot CLI
  sessions only under `copilot_cli`).
- **Dependencies:** `dirs` 6 to 7. Its only upstream change is Windows
  `preference_dir`, which FAD does not call; the home, config and data
  directories it uses are unchanged. `zstd` stays on 0.13, the version cass
  uses.

## [0.3.8] -- 2026-10-08

Published from `main`.

### Fixed

- **`CASS_EXCLUDE_PATHS` matches every spelling of an excluded path.** The
  Claude Code, Codex and Pi-family readers compared each source with the
  entries as written, so an entry given as a relative path, through `..` or
  through a symlink did not exclude anything, and on Windows neither did a
  differently-cased spelling of an existing directory. Entries are now also
  kept in absolute form (a relative entry joins the working directory) and as
  the canonical form of their nearest existing ancestor, and a source that
  does not match as given is resolved the same way and compared again. With
  exclusions set, a source whose location cannot be resolved is treated as
  excluded; with none set, nothing touches the filesystem. These are the rules
  cass applies to raw-mirror capture (cass bead 0f1k0).

### Changed

- README: `CASS_EXCLUDE_PATHS` is honored by the Claude Code, Codex and
  Pi-family connectors; hosts filter other connectors' conversations by
  `source_path`.

## [0.3.7] -- 2026-10-07

Published from `main`: the Pi-family work below, plus everything in 0.3.6
(compressed Codex rollouts, the Codebuff failure-count wording).

### Added

- **`pi_durable` connector
  ([#28](https://github.com/Dicklesworthstone/franken_agent_detection/issues/28)):**
  reads Pi's experimental durable harness (`@earendil-works/pi-durable`).
  SQLite stores (the host's
  `~/.pi/agent/experimental/durable-sessions/<cwd-hash>/<ms>-<uuid>/session.sqlite`,
  schema version 1) are opened read-only in one snapshot that includes the
  live WAL (new `pi-durable` feature, part of `all-connectors`). JSONL
  commit-log stores (`main.jsonl` plus `doc-<id>.jsonl` sidecars, format 1)
  are found under explicit roots and need no SQLite. Only committed state is
  read: torn final markers, corrupt markers and unconfirmed sidecar records
  are ignored and reported. Each conversation in a store (root, forks,
  task-owned children) becomes its own conversation with only its own
  entries; `metadata.parent` / `metadata.owner` link forks and children.
  Messages record `in_active_context` (newest reset/compaction `head` and
  per-target `edits` applied). `pi.system` prompts, task checkpoints and
  application documents are never indexed; the working directory comes from
  the conversation's `pi.agent` document. Unsupported versions, remote SQLite
  stores and builds without SQLite support are reported through
  `PiDurableConnector::store_diagnostics`. Exact token usage is extracted.

- **Pi / Oh My Pi archive fidelity
  ([#27](https://github.com/Dicklesworthstone/franken_agent_detection/issues/27)):**
  the shared pi-family parser now keeps `compaction` and `branch_summary`
  summaries, `custom_message` entries and in-message `custom`/`hookMessage`
  roles, and `bashExecution` shell runs, which were previously dropped. Each
  message's `extra.cass` names its `entry_kind`/`source_role`, entry and
  parent ids, source line, and whether it is `on_active_branch` (pi's current
  leaf walked to its root) and `in_active_context` (latest compaction and
  `context_edit`s applied). Abandoned branches stay indexed. Conversation
  metadata gains `tree` (integrity, leaf/branch counts, active leaf),
  `session_version`, `parent_session`, and compaction/system-message counts.
  Session names (`session_info`) and labels are used.
- **`pi_agent_rust` SQLite sessions (`pi-sqlite` feature, part of
  `all-connectors`):** `<timestamp>_<uuid>.sqlite` sessions (the
  `session_store = "sqlite"` backend), previously only reported as
  unsupported, are now indexed. Their `pi_session_header` /
  `pi_session_entries` rows are the JSONL wire records and go through the
  same branch-aware parser (`metadata.storage = "sqlite"`), read-only in one
  snapshot including a live WAL. A same-stem JSONL twin wins. Discovery lists
  the database and its WAL. Without the feature they are still reported by
  `unsupported_store_diagnostics`.
- **Pi-family headers:** an explicit `leafId` (pi_agent_rust) selects the
  active branch (`tree.active_leaf_source = "header_leaf_id"`), and
  `branchedFrom` is read as fork ancestry like `parentSession`.
- **Resumable ingestion for `pi_agent`, `omp` and `pi_durable` (FAD#22):**
  all three now stream (`supports_streaming_scan`) and report per-source
  lifecycle events (`supports_source_boundaries`). Each pi session file or
  SQLite session is one source; each durable store is one source completed
  after all its conversations (a SQLite WAL is a required sidecar). Discovery
  and scans share one traversal, so their source identities match exactly.
- **Pi / Oh My Pi token usage:** token extraction reads pi's exact assistant
  `usage` block (and compaction/branch-summary generation usage) instead of
  estimating from content; `omp` is now covered too.

### Fixed

- **Pi / Oh My Pi model attribution:** an assistant message without
  `message.model` inherits the model selected on its own branch, never a
  sibling branch's later `model_change`. Conversation-level `model_id` /
  `provider` are the active branch's. Broken trees (missing parent, cycle)
  fall back to file order and say so in `tree.integrity`.
- **Pi / Oh My Pi:** system messages and compaction system checkpoints
  (prompt sections, tool declarations) are no longer indexed as conversation
  text.
- **Tests:** `cargo test` no longer needs `RUST_MIN_STACK` exported by hand:
  `.cargo/config.toml` raises the test-thread stack for fsqlite's large debug
  futures.

## [0.3.6] -- 2026-10-07

Published from the `release/0.3.x` branch (0.3.5 plus the entries below), so
the Pi-family work in 0.3.7 is not in it.

### Added

- **Codex: compressed rollouts (`codex-zstd` feature,
  [cass#513](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/513)):**
  Codex's `local_thread_store_compression` replaces a finished session's
  `rollout-*.jsonl` with `rollout-*.jsonl.zst`, which the connector did not
  discover, so those sessions were never indexed. With `codex-zstd` (in
  `all-connectors`) it reads them. A compressed session has the id, messages,
  workspace and metadata of its plain form, so a session indexed before
  compression is the same session after it, and discovery reads the plain file
  while both exist. The decoded text is held to the rollout byte budget: a
  length past the budget that the frame header declares is refused before
  decoding, and decoded text past it fails with `ErrorKind::FileTooLarge`. A
  file cut short fails with `UnexpectedEof`, and bytes that are not one zstd
  stream fail too, so a shortened session is never emitted. A compressed
  session is sized by its declared text for large-session compaction, as its
  plain form is. New public helpers in `connectors::codex`:
  `is_compressed_rollout`, `rollout_session_path`, and with the feature
  `compressed_rollout_declared_len` and `decompressed_rollout`, for hosts that
  re-read a rollout.

### Fixed

- **Codex:** a rollout named `.JSONL` or `.JSON` in another letter case was
  discovered but parsed as neither format, so its session was dropped. The
  parser is now chosen from the same case-insensitive name match as discovery.

### Changed

- **Codebuff / Freebuff:** a scan failure's count of further failed
  transcripts reads "(and N more transcripts failed)" instead of "unparseable",
  since a read can fail as well as a parse.

## [0.3.5] -- 2026-10-05

### Fixed

- **Codebuff / Freebuff: one unparseable transcript no longer hides the
  store's other chats**
  ([`a7b0dc9`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/a7b0dc9),
  cass GH #511). The scan stopped at the first transcript that failed to
  parse, for example one truncated by a crash mid-write, so every other chat
  in the store went unindexed. Each chat that parses is now emitted, and the
  scan then fails with the first bad transcript's path and cause in its top
  message, plus how many more failed. The original error stays in the
  chain, so an I/O cause is still classified as I/O. The collecting
  `scan()` still returns the error rather than a partial store.

## [0.3.4] -- 2026-10-05

### Fixed

- **Codebuff / Freebuff: native transcripts index**
  ([`8fb564b`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/8fb564b),
  cass GH #511). The CLI writes `ChatMessage.timestamp` with
  `formatTimestamp()`: a locale time of day such as `"01:15 PM"`, with no date
  or zone. The connector required a full timestamp, so every native transcript
  failed with "invalid shared CLI timestamp" (the GH #423 fixtures used ISO
  timestamps the CLI never writes). The instant now comes, in order, from an
  ISO-8601 `timestamp` (a corrupt one is still an error), then from the
  `Date.now()` milliseconds in the message ID (`user-<ms>`, `ai-<ms>-<hex>`,
  `error-<ms>`, …). Otherwise it is unknown. A time of day is never combined
  with a guessed date or zone. Each message records the rule in
  `extra.codebuff_created_at_source` (`timestamp`, `message_id_epoch_ms`,
  `unavailable`) and keeps the native display string. A conversation with no
  message instant takes `started_at` from its chat directory, which the CLI
  names with the chat's ISO creation time.

## [0.3.3] -- 2026-09-28

### Fixed

- **OpenCode 2.x sessions are indexed**
  ([`7f4c2dd`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/7f4c2dd),
  cass GH #504). OpenCode 2.0.x keeps sessions in `session_v2` and their
  transcripts in `session_message`, next to the 1.x `session`/`message`/`part`
  tables; the connector read only the 1.x tables, so a session created on 2.x
  was never indexed. It now reads both. A session migrated from 1.x (same id in
  both schemas) is indexed once, with its 2.x metadata and transcript. 2.x rows
  are ordered by `seq` and rendered like 1.x parts: user and synthetic text;
  assistant text, `[Reasoning]` and tool text results as `[Tool Output]`
  (author = the model id); system, skill, shell and completed compaction rows.
  `idle` and the `*-switched` events add no message. Later 2.x builds that keep
  2.x sessions in `session` itself are read the same way. Conversation metadata
  gains `opencode_schema` (`v1` or `v2`).
- **OpenClaw: zstd-compressed transcript events no longer drop the store**
  ([`8dd0b35`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/8dd0b35),
  GH #25). Rows whose `event_json` is NULL and whose JSON sits in a Zstandard
  frame in `event_zstd` are decoded within OpenClaw's own bounds; a row that
  still cannot be decoded is skipped on its own instead of failing the query
  for every session. New optional dependency `zstd` 0.13 behind
  `openclaw-sqlite`.

## [0.3.2] -- 2026-09-26

### Fixed

- **Embedders can raise the Codex rollout admission budget again**
  ([`7947f9c`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/7947f9c)).
  0.3.1's primary rollout reader refused every Codex rollout over 100 MiB as
  invalid data, so cass's `CASS_CODEX_MAX_SOURCE_BYTES` (up to 1 GiB) no longer
  indexed anything larger. The reader streams through a length-bounded handle,
  so the cap is an admission budget, not a memory bound: the 100 MiB default
  stays, and `connectors::codex::set_codex_rollout_byte_budget` /
  `codex_rollout_byte_budget` let an embedder apply its own policy.
  `ScanContext` is unchanged.

## [0.3.1] -- 2026-09-25

### Fixed

- **Claude Code prompts typed while the agent is mid-turn are indexed**
  (cass GH #500, [`b2d5705`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/b2d5705)).
  Claude Code stores them as `attachment` records with
  `attachment.type:"queued_command"`, which the JSONL parser dropped. Prompt-mode
  queued commands from a person (`origin.kind:"human"`, or no origin in older
  builds) are now user messages in transcript order; peer, `isMeta`,
  task-notification and empty prompts are still skipped.
- **`CASS_EXCLUDE_PATHS` is honored by the Codex and Pi-family connectors**
  during discovery and scanning, before any metadata, source hook or parse
  (cass GH #486, [`7b08fa9`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/7b08fa9),
  [`7edeb8d`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/7edeb8d)).
- **Session byte caps are enforced while reading**, not after: a growing or
  metadata-less source can no longer be read whole before the 100 MiB cap
  applies ([`6c62692`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/6c62692)).
- **Codex reads reject incomplete primary sources** (unfinished final records,
  appends, truncation or replacement during the read) before emitting a
  conversation ([`8d9eebf`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/8d9eebf)),
  and **independent repeated user prompts are preserved** instead of being
  deduplicated session-wide ([`a112e07`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/a112e07)).

## [0.3.0] -- 2026-09-16

### Added

- Codebuff / Freebuff CLI transcript scanning through the shared Manicode
  projects store, behind `codebuff` and included in `all-connectors`. The
  connector preserves source identity, tool calls, and explicit workspace
  metadata without guessing which product wrote the shared format.
- An all-connectors regression exercises real Devin SQLite session discovery
  and scanning, including source bytes and timestamp preservation.

### Changed

- SQLite connectors now use FrankenSQLite `0.4.1` and Asupersync `0.5.0`
  together. Consumers must align their runtime and engine dependencies with
  these versions; the synchronous connector API remains available.
- The crate package explicitly includes source, fixtures, and documentation,
  preventing remote build caches and temporary artifacts from being shipped.

### Fixed

- Read transactions roll back when a callback or row mapper unwinds, preserving
  the original panic and leaving the connection usable by the caller.
- SQLite bridge runtime construction errors propagate as `FrankenError` instead
  of panicking. Best-effort connection close logs a runtime construction error.

## [0.2.4] -- 2026-09-10

A regression fix plus two connector additions. **Downstream consumers on 0.2.3
should take this release**: 0.2.3 silently dropped workspace attribution for
legacy Copilot CLI sessions.

### Fixed

- **Copilot CLI legacy `history.json` sessions lost their workspace** (cass
  regression, found by cass's `connector_copilot` suite). Splitting the CLI
  parser out of `copilot.rs` into `copilot_cli.rs` for 0.2.3 carried over the
  `cwd` / `workingDirectory` / `workspace` aliases but not `workspacePath`,
  which is the key legacy history-session-state JSON actually uses. Those
  sessions came back with `workspace: None`, so workspace-scoped filtering and
  search silently skipped them. The alias is restored at the end of the chain,
  so existing precedence is unchanged: `cwd`, `workingDirectory` and
  `workspace` still win when present. Non-string, nested and message-level
  `workspacePath` values are rejected rather than coerced. Covered by
  `scan_legacy_history_workspace_path_preserves_identity_and_source` and
  `scan_legacy_workspace_path_preserves_existing_alias_precedence`, which also
  pin source bytes, mtime, unicode titles and identity.
- **Cursor Agent workspaces are attributed from `.workspace-trusted`, not from
  the hyphenated project-directory slug.** Project directory names collapse
  separators and literal hyphens, so a workspace named `parent-project/my-app`
  and one named `parent/project/my/app` encode identically and
  `decode_agent_workspace` had to guess. The transcript's `.workspace-trusted`
  sidecar is now read for the explicit `workspacePath`. Unix, drive-letter and
  UNC absolute paths are accepted (an exported source need not exist on the
  scanning host); control characters and relative values are rejected.
  Attribution metadata reports `workspace_trusted` or `unresolved`. The sidecar
  is discovered as a `MetadataSidecar` and its mtime triggers a rescan even
  when the JSONL itself is unchanged.
- **Cursor project-slug collision comparison treats `:` as a path separator.**
  A Windows drive prefix (`C:`) encodes to the same slug as a POSIX path with
  extra segments, which made the guessed-vs-explicit workspace test invalid on
  hosts whose temp path contains a drive letter.
- **Prime watch roots stay exact and reject foreign stores.** Prime's shared
  `source_roots` expanded an explicit JSONL file or a configured sessions
  directory into nothing, so watch-once and live watch of
  `PRIME_AGENT_SESSION_DIR` discovered zero sessions. `append_explicit_roots`
  now retains an owned file or subtree when canonical containment proves it
  lives under a Prime store or the winning environment override, including
  tilde expansion and remote `ScanRoot` provenance. Ownership is path-based,
  not wire-format-based: the JSONL header is shared with Pi and OMP, so a
  parseable session is not sufficient, and both sides are canonicalized so a
  `..` escape cannot claim another provider's logs. Pi, OMP and generic-log
  paths stay rejected even when they hold a validly Prime-shaped session.

### Added

- **Grok Bot desktop replica scanning** behind the new opt-in `grok-bot`
  feature (also included in `all-connectors`). Grok Bot stores lossy FIFO
  transcript replicas under
  `~/Library/Application Support/Grok Bot/sand-client-persistence`, distinct
  from the existing Grok CLI connector, so it is registered as its own
  `grok_bot` provider (slug aliases `grok_bot` / `grok-bot`). The connector
  admits lowercase unpadded RFC4648 replica filenames and `schemaVersion` 1
  `value.entries`, with an explicit message/send-message text allowlist:
  roster, secret, approval, widget and attachment payloads are never indexed.
  Identity is account+agent rather than session or workspace; provider entry
  IDs are retained so hosts can reconcile FIFO rewrites, while `idx` is
  document order within the current window only. Metadata discloses that this
  is chat-only, incomplete rolling history. `CASS_GROK_BOT_DATA_ROOT`
  overrides the macOS default.

### Changed

- `default_database_path` is gated behind the existing `devin` feature.

## [0.2.3] -- 2026-09-07

### Added

- **Devin CLI session scanning** (cass #449) behind the new `devin` feature.
  The connector reads the CLI's shared read-only store
  (`~/.local/share/devin/cli/sessions.db`; `CASS_DEVIN_DATA_ROOT` may name the
  file, its `cli` dir, or the `devin` data root — detection honors the same
  override). `message_nodes` is a forest of retries/edits, so each session is
  projected along the `parent_node_id` chain ending at
  `sessions.main_chain_id` (cycle- and depth-guarded); `hidden` sessions are
  skipped like `devin list`; `system` nodes are dropped; assistant
  `tool_calls` become `NormalizedInvocation`s; inline base64 `images` are
  replaced by `[image]` markers so payloads never reach the index. Without the
  feature the connector stays detection-only. Devin's cloud sessions are not
  on disk and are out of scope.

### Fixed

- **Shelley discovery names the same path as scan.** `scan()` reports each
  conversation's `source_path` as the canonical database path (a store
  reached through a symlink dedupes to one identity), but
  `discover_source_files()` emitted the raw candidate path, so on a
  symlinked root the source-boundary contract could not pair a conversation
  with its source; the WAL/SHM sidecars followed the raw path too. Discovery
  now canonicalizes the admitted database before listing it and its
  sidecars. Surfaced by the `scan_projects_roles_order_and_identity`
  discovery-covers-scan assertion, which fails on macOS (`/var` →
  `/private/var` temp dirs) and passes on Linux.
- **Antigravity detection and scanning cover the IDE store, not just the
  `agy` CLI** (cass #454). The connector only probed
  `~/.gemini/antigravity-cli`, so sessions written by the Antigravity IDE to
  the structurally identical `~/.gemini/antigravity/` tree
  (`brain/<uuid>/.system_generated/logs/transcript.jsonl` +
  `conversations/<uuid>.db`) were never indexed unless the user found
  `CASS_ANTIGRAVITY_DATA_ROOT`. With the override unset, both bases are now
  probed (detection and scan) and every root that exists is indexed. Store
  provenance is recorded so the two can never collide in
  `(agent, external_id)`-keyed consumers: a conversation under the IDE base is
  emitted with `external_id = "ide/<uuid>"`, the CLI (and any unclassified
  base such as a fixture or relocated mirror) keeps the bare `<uuid>`, and
  every conversation carries `metadata.layout` (`"ide"`/`"cli"`) and
  `metadata.data_root`. `CASS_ANTIGRAVITY_DATA_ROOT` still replaces the pair
  with one explicit base. `antigravity-ide` joins the slug aliases.
- **Claude Code detection honors `CLAUDE_CONFIG_DIR` and `XDG_CONFIG_HOME`**
  (cass #448, follow-up to cass #214). The connector's root resolver already
  scanned `$CLAUDE_CONFIG_DIR/projects` / `$XDG_CONFIG_HOME/claude-code/projects`,
  but the registry probe only checked `~/.claude`, `~/.config/claude` and the
  macOS Desktop dirs, so a redirected profile on a machine with no legacy
  `~/.claude` reported "not detected" and was never scanned. `env_override_roots`
  gains a `claude` arm (`CLAUDE_CONFIG_DIR` replaces the defaults, like the
  resolver) and the default probe adds `$XDG_CONFIG_HOME/claude-code`
  (additive, so `~/.claude` users with a global `XDG_CONFIG_HOME` stay
  detected).
- **Muse default-detection no longer ignores a Cursor-style base `data_dir`.**
  The muse connector was the last of the three single-surface connectors
  (with Grok and Antigravity, both fixed in 0.2.2) whose default-detection
  scan probed the machine's real store unconditionally: a `data_dir` that is
  itself a muse base (`sessions/` tree) or the `sessions/` dir never scoped
  the scan, so fixture/mirror scans collected — or missed — sessions from
  `~/.local/share/muse` depending on the machine. `CASS_MUSE_DATA_ROOT`
  keeps precedence so CI redirection is unaffected.
- **Goose, Hermes, and Crush sqlite scans no longer double-probe the
  machine's real store in default-detection mode.** Their JSONL sides
  already scoped a `data_dir` that held connector storage, but the sqlite
  side pushed BOTH the `data_dir` candidate and the system store
  (`~/.goose/sessions.db`, Hermes `state.db`, crush global + per-project
  dbs), so scoped fixture/mirror scans collected foreign sessions from the
  local machine. A `<connector>` db under `data_dir` now scopes the scan;
  only otherwise does it fall through to the system store. Env overrides
  (`GOOSE_SQLITE_DB`, `HERMES_SQLITE_DB`, `CRUSH_SQLITE_DB`) keep
  precedence, and scan/discovery parity holds. Regression tests pin exact
  source paths for all three.
- **Codex token usage is captured from real rollouts again.** The
  `token_count` reader expected flat `payload.{input_tokens,output_tokens}`
  — a shape that exists only in a repo fixture. Every sampled real rollout
  (2026-01..2026-08) nests per-turn usage at `payload.info.last_token_usage`,
  so ALL codex token accounting silently dropped. The nested block is now
  parsed (`cached_input_tokens` mapped to cache reads; cumulative
  `info.total_token_usage` deliberately NOT attached per turn), the same
  stale fallback in `token_extraction::extract_codex_tokens` is fixed, and a
  regression test uses a real payload shape.
- **Claude Code tool results are no longer dropped wholesale.** Tool
  results ride in `type:"user"` entries as `content:[{type:"tool_result"}]`
  blocks, which `flatten_content` ignores — so every result entry failed the
  empty-content check and vanished (~30-40% of real entries per measured
  transcript), leaving invocations with call_ids but zero outputs. They are
  now emitted as first-class `role:"tool"` messages carrying `tool_use_id`.
- **Dual-stream Codex rollouts no longer duplicate user prompts.** Files
  from the Jan–Jun 2026 era record each prompt both as
  `event_msg/user_message` and as a `response_item` user record (33/61
  sampled files); the event_msg copy is now suppressed when the same text
  arrived via response_item, and token counts no longer attach to synthetic
  `[Tool: …]` placeholder messages.
- **Cursor conversations are deduped across mirrored databases**, matching
  the opencode fix: globalStorage/workspaceStorage mirrors or overlapping
  explicit roots emitted the same composer twice. A failed Cursor bubble
  range-query is also surfaced at warn instead of silently emptying the
  conversation, and OpenCode SQLite queries guard NULL/BLOB id, key and
  data cells on every query variant (one malformed row used to abort an
  entire store at debug-level silence) with store failures escalated to
  warn. Codex cache hits are preserved under their own
  `cached_input_tokens` key rather than remapped onto the additive
  `cache_read_tokens` contract; Claude tool results carry `is_error`.
  Cursor and OpenCode row-level `since_ts` filters now apply the same
  −1s granularity slack as `file_modified_since`, closing an
  incremental-scan window where a conversation touched right around the
  watermark was skipped on every subsequent run.
- **The 100MB scan cap (chatgpt policy) now applies everywhere**: a shared
  `read_capped` helper (pre-read stat + post-read backstop) covers cursor
  agent transcripts, copilot-vscode native sessions, amp threads,
  opencode session/message/part files, codex legacy `.json` rollouts,
  gemini legacy whole-file sessions, and
  pi-family transcripts; UTF-8 BOMs are stripped on first-line parses in
  codex, claude_code, kimi, and opencode message/part files so leading
  records survive; `file://localhost/path` URIs no longer decode to bogus
  relative paths, while authority-less drive forms (`file://C:/x`) keep
  their path intact (cursor + copilot_vscode); Copilot assistant turns keep
  their request timestamp; amp's cross-root dedupe key is lossless;
  pi-family homes are canonicalized once per scan so symlinked agent dirs
  dedupe correctly; and `parse_timestamp` recognizes microsecond epochs
  instead of reading them as milliseconds ~55 millennia out.
- **Substring storage predicates replaced with structural checks**
  (qwen, clawdbot, vibe, factory): default detection no longer
  mis-scopes onto lookalike directories such as
  `/home/u/.vibe-backup/logs/session-archive` or
  `/home/u/factory-reset/sessions-archive`, which previously hijacked
  the scan away from the real store and silently emitted nothing for
  this connector.
- **Claude Code surfaces subagent provenance and its own generated
  titles.** Transcripts under a session's `subagents/` directory now carry
  `metadata.sidechain = true` and the parent session id, and Claude's
  `ai-title` records are preferred over first-line truncation when naming
  conversations.
- **Kimi Code token accounting works.** The documented `usage.record`
  event was parsed nowhere; it is now attached to the latest assistant
  turn as API-sourced token usage (tolerant of flat and nested field
  spellings), instead of being silently ignored.

### Changed

- **Amp conversation identity no longer uses bare file stems.** A stem
  like `thread.json` is shared by every thread in a store and collided
  downstream. The thread's own `id` field is preferred, falling back to
  the root-relative path, then the full path. Downstream consumers keying
  on slug + external_id will see new identities for id-less exports.
- **Claude Code titles skip harness-injected context** (`# AGENTS.md`
  instructions, `<environment_context>`, `<session_context>`,
  `<user_instructions>` headers) via a shared helper also used by codex
  and gemini title selection.

### Added

- **Default-detection scoping regression tests** for grok, antigravity, and
  muse: a `local_default` scan over a fixture laid out as each connector's
  real store must index exactly the fixture's sessions, which fails on
  pre-fix code on any machine (empty system store yields nothing to leak,
  and the assertion pins exact source paths).
- **Schema conformance contract is enforced, not decorative.** The
  `validate_conversation`/`validate_message` checkers were dead code — the
  "Schema Conformance" contract gated nothing. A new conformance test
  scans each checked-in fixture store (antigravity, codex, openhands) and
  validates every produced conversation and message against it: non-empty
  slug/source path, sequential message indices, standard roles,
  well-formed invocation kinds, and consistent time bounds.
- **Second fresh-eyes sweep across the copilot family and six mid-tier
  connectors.** The VS Code native chat-store pipeline — advertised by
  discovery with `required_for_reconstruction` but never called from
  `scan()` — is now scanned, with cross-surface external-id dedupe;
  qwen default detection scopes exclusively instead of scanning both the
  pinned mirror AND live `~/.qwen/tmp`; cline, aider, and qwen enforce
  the 100MB scan cap on their largest reads; vibe and clawdbot discovery
  dedupe across overlapping/symlinked roots like their scans do; Claude
  tool results carry `is_error`; copilot-vscode legacy state-db failures
  warn instead of vanishing; native-store segment matching is
  case-insensitive so a case-altered mirrored `data_dir` still pins; BOM
  first-record loss fixed in factory/clawdbot/vibe; and detection
  determinism now compares full agent vectors rather than just counts.
  Copilot CLI dual-ingestion cleanup is tracked separately (bead).

## [0.2.2] -- 2026-08-24

Post-0.2.1 fix wave: connector correctness fixes surfaced by a cross-connector
audit, plus registry invariant hardening.

### Fixed

- **OpenCode no longer loses or duplicates sessions three ways**.
  Sessions whose timestamps are all unparseable are kept instead of being
  pruned forever by every incremental scan (the `since_ts` filter now applies
  only when a timestamp actually parsed); a `seen_db_session_ids` set spans
  all db candidates so stale migrated databases (`~/.config/opencode` vs
  `~/.local/share`) stop double-indexing shared session ids, while
  conversations with no `external_id` pass through uncollapsed; and a
  leading UTF-8 BOM is trimmed before JSON parsing instead of skipping the
  whole file.

- **Muse unsequenced records keep append order, and workspace inheritance
  survives unreadable lines.** A record without `sequence` used to fall back
  to `i64::MAX - lineno`, emitting the unsequenced tail in REVERSED order
  after every sequenced record; the two-band sort key keeps that tail after
  all sequenced records but in file order. The subagent parent-transcript
  workspace lookup skips an unreadable line instead of aborting, so one bad
  region no longer erases workspace inheritance. Regression tests cover both
  behaviors.
- **Clawdbot dedupes session files across overlapping scan roots.** The
  connector walked each root independently and emitted shared files once per
  covering root; a `HashSet` of shared `dedupe_path_key`s now spans ALL
  roots, checked before the mtime filter.
- **ChatGPT enforces the 100MB read cap after the read too**, closing the
  bypass where a pre-read `fs::metadata` error skipped the size guard
  entirely.
- **Amp threads are keyed by path, roles normalized, and workspace URIs
  percent-decoded**; role-less Factory entries default to `assistant`
  instead of `"unknown"`.
- **Aider, copilot-cli, and cursor no longer silently discard sessions.**
- **Grok detection honors `GROK_HOME`** when resolving override roots.
- **Cursor default-detection no longer leaks the machine's real
  `~/.cursor/projects` into scoped scans.** When a scan's `data_dir` is
  itself a Cursor base (fixture, mirror, or alternate install), Agent
  transcripts were still collected from the system projects root — the one
  connector surface that ignored the Composer root policy — duplicating or
  polluting results on machines with local Cursor data. Agent-transcript
  discovery now mirrors the Composer policy (`data_dir` base wins;
  `CASS_CURSOR_PROJECTS_ROOT` still takes precedence for CI). Regression
  test covers a combined composer + agent-transcript base.

- **Antigravity and Grok default-detection scan roots are scoped the same
  way as Cursor's** -- a scan whose `data_dir` is itself an agent base no
  longer leaks the machine's real home-directory roots into fixture or
  mirror scans
  ([`5d4996e`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/5d4996e)).

### Added

- **Registry invariant hardening**: factory slugs are canonicalized,
  duplicate registrations are rejected, and the factory cross-check is
  feature-aware — the slug-set drift class caught by hand during 0.2.x now
  fails CI mechanically.

## [0.2.1] -- 2026-08-23

Patch over the 0.2.0 window, from a fresh-eyes audit of everything that
shipped in it.

### Fixed

- **Pi-family discovery no longer downgrades remote scan roots to local**.
  The shared `pi_wire::discover_sources` helper took bare paths and
  re-wrapped every home in `ScanRoot::local`, so `DiscoveredSourceFile`
  entries for remote roots lost their `Origin` (Ssh) and platform hint —
  fields downstream consumers key mirroring and path-mapping decisions off.
  The helper now takes full `ScanRoot`s; the `pi_agent` and `omp` callers
  pass `source_roots()` through untouched. Regression tests on both
  connectors prove remote provenance survives discovery end-to-end.

### Added

- **Registry invariant test**: all five registration points
  (`KNOWN_CONNECTORS`, canonical alias arms, `default_probe_roots`,
  `default_probe_paths_tilde`, the factory list) must agree exactly with one
  slug set. Two sibling rows were silently dropped by range edits during the
  0.2.0 window (caught by hand); this class of mistake now fails CI
  mechanically.

---
## [0.2.0] -- 2026-08-23

First-class Oh My Pi (`omp`) support plus dependency refresh.

### Added

- **Oh My Pi (`omp`, <https://omp.sh>) connector** — `OmpConnector` is now a
  first-class connector slug instead of a piggyback surface on `pi_agent`.
  omp pins its session store to `~/.omp/agent/` (no relocation env var in
  the CLI itself), so detection probes `~/.omp/agent/sessions` first and the
  parent second; `CASS_OMP_DATA_ROOT` overrides detection for tests and CI,
  and the aliases `oh-my-pi` / `omp` both canonicalize to `omp`. Scanning
  covers main transcripts
  (`sessions/<safe-path>/<timestamp>_<uuid>.jsonl`) and sub-agent
  transcripts (`<timestamp>_<uuid>/<AgentName>.jsonl`), handles omp's
  standalone `title` entries (preferred over the session-header title) and
  bare-`model` `model_change` records, and stamps conversations with
  `agent_slug: "omp"`.
- **Named-profile provenance for omp homes**
  (`franken_agent_detection#17`): profile-aware scan entry points tag every
  conversation with `metadata.profile` so consumers can reconstruct
  `omp --profile <name> --resume <id>`; `OMP_PROFILE` takes precedence over
  legacy `PI_PROFILE`, mirroring upstream `resolveProfileEnv`.
- **Shared pi-family wire parser** (`connectors/pi_wire.rs`): the JSONL v3
  traversal/parsing primitives moved out of `pi_agent.rs` into one module
  consumed by both the `pi_agent` and `omp` connectors, so the two
  distributions can no longer drift apart at the parser level.

### Changed

- **`pi_agent` is scoped back to `~/.pi/agent`** (behavior change): with omp
  owned by its own connector, `pi_agent` no longer walks `.omp` trees by
  default. Machines with both distributions now get correctly attributed
  conversations per slug instead of double-counted sessions; explicit scan
  roots are unaffected.
- Dependencies refreshed: `aes-gcm` 0.10 → 0.11 (with the deprecated
  `Nonce::from_slice` call migrated to `TryFrom` + `&nonce` decrypt),
  `base64` 0.22 → 0.23, `serial_test` 3 → 4, and the SQLite engine pair
  moved in lockstep (`fsqlite` 0.3.8 with `asupersync` 0.4.9).

### Fixed

- Restored the `"open-claw"` alias arm in `canonical_connector_slug` that an
  insertion during this window accidentally dropped.
- omp root discovery existence-gates its expansion candidates so unrelated
  explicit scan roots cannot fabricate phantom `.omp/...` probe paths.

---

Current window after the [`v0.1.10`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.10)
GitHub Release (tag [`f68fc8b`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/f68fc8bb0efe8027a99531b90c555a77bc6fabd7),
2026-08-14; Release published 2026-08-16) through HEAD
[`4f60c71`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/4f60c71e8b2c6016ffd928b339ec6848b1466666)
(2026-08-19): 3 non-merge commits.

### Delivered capability

- VS Code native Copilot chat-session store is now a scan surface (#16).
- `UPGRADE_LOG.md` lives under `docs/planning/`; skill-loop scratch is gitignored.

### Closed workstreams

- [#16](https://github.com/Dicklesworthstone/franken_agent_detection/issues/16) VS Code native Copilot store.
- Tracker: [`.beads/issues.jsonl`](https://github.com/Dicklesworthstone/franken_agent_detection/blob/main/.beads/issues.jsonl).

### Added

- **VS Code native Copilot chat-session store** ([#16](https://github.com/Dicklesworthstone/franken_agent_detection/issues/16)).
  Scan now covers VS Code's native Copilot chat-session store in addition to
  the existing Copilot surfaces.

  [`c8816ff`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/c8816fff484378f362dd517f1f0dd9691c8aeb5a)

### Janitor docs-reorg (2026-08-19)

`UPGRADE_LOG.md` moved to
[`docs/planning/UPGRADE_LOG.md`](docs/planning/UPGRADE_LOG.md).
Skill-loop scratch is gitignored. No connector behavior change.

**Representative commits**
- [`80bd71f`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/80bd71fa90b21c440d43d0569bd0740c7ef08132) — `chore(janitor): untrack skill-loop scratch; move root planning docs into docs/planning/`
- [`4f60c71`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/4f60c71e8b2c6016ffd928b339ec6848b1466666) — `chore(janitor): relocate remaining root reports and planning docs`

---

## [0.1.10] -- 2026-08-14

GitHub Release [`v0.1.10`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.10)
published 2026-08-16. Tag points at
[`f68fc8b`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/f68fc8bb0efe8027a99531b90c555a77bc6fabd7).
Cargo is `0.1.10`.

### Added

- **Muse Code (Meta) connector** per
  [#15](https://github.com/Dicklesworthstone/franken_agent_detection/issues/15)
  field report.
  [`f68fc8b`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/f68fc8bb0efe8027a99531b90c555a77bc6fabd7)

- **Grok Build connector (`GrokConnector`)** — full parser + factory for
  xAI's official `grok` coding CLI
  (Dicklesworthstone/coding_agent_session_search#328). Reads `$GROK_HOME/sessions/`
  (default `~/.grok/sessions/`), whose layout is
  `sessions/<percent-encoded-cwd>/<session-uuid>/`: `updates.jsonl` (the ACP
  session-update stream the CLI's own docs call the authoritative
  conversation log) is the primary read path, `summary.json` supplies
  metadata (id, cwd, title, timestamps, `current_model_id`), and
  `chat_history.jsonl` is a fallback so user prompts still index when every
  model call in a session failed. The empirical grok-0.2.103 line envelope
  (`method: "_x.ai/session/update"`, `params.update.sessionUpdate`,
  `_meta.agentTimestampMs` at either level) is parsed tolerantly; ACP chunk
  kinds (`user_message_chunk` / `agent_message_chunk` /
  `agent_thought_chunk`) coalesce into single messages, `tool_call` /
  `tool_call_update` become `tool`-role messages with structured
  invocations and streamed output (updates supersede one another), and
  unknown kinds (`hook_execution`, `retry_state`, `plan`, future additions)
  are skipped without dropping the session. Workspace resolution prefers
  `summary.json` `info.cwd`, then a group-level `.cwd` file, then
  percent-decoding the group directory name. Registered in
  `get_connector_factories` as `grok`; streaming scan + source discovery
  (`updates.jsonl` primary, `chat_history.jsonl` + `summary.json`
  sidecars) included, with synthetic-fixture tests for chunk coalescing,
  tool-call lifecycle, the chat-history fallback, cwd decoding, and
  scan-root flexibility.
  [`e90eb77`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/e90eb77744a67c43381bd61a1ef8d95efc4ae10a)

- **Kimi Code current layout** alongside legacy `~/.kimi`, including the
  current event schema (cass#351).
  [`f685a69`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/f685a69b9ed77f51f05256dd0e35852e16a7817b)

- **Oh My Pi (`omp`) sessions** on the `pi_agent` connector: probe roots and
  sub-agent transcripts. `PI_SESSIONS_DIR` is honored; unsupported V2/SQLite
  stores diagnose instead of silently dropping.
  [`1a25887`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/1a258873315644914e81d637d651673ac9211e3b)

### Changed

- **OpenCode incremental SQLite scan** skips old sessions' message/part decode
  (cass#372). Optional `ScanContext` progress-tick for long scans (cass#373).
  Remote-root scans never pull local canonical DBs (cass#357).
  [`63b19eb`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/63b19eb846262b8cc15877c2577519f82263fbcd)

- **fsqlite 0.2 async engine** bridged through an asupersync sync wrapper;
  lockstep bump to fsqlite 0.3.0 + asupersync 0.4.3.
  [`530d8a9`](https://github.com/Dicklesworthstone/franken_agent_detection/commit/530d8a91081e4c5cd45651789312c6dcbafd4afa)

---

## [0.1.9] -- 2026-06-30

GitHub Release [`v0.1.9`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.9)
(published 2026-07-02).

### Fixed

- **Codex connector now captures modern `output_text` assistant messages and
  `response_item` tool calls/results** ([#13]). Modern Codex rollout JSONL
  (Codex Desktop / Responses-API format) encodes assistant text as
  `{"type":"output_text"}` content blocks and encodes tool activity as
  `response_item` payloads (`function_call`, `function_call_output`,
  `custom_tool_call`, `custom_tool_call_output`) rather than
  `event_msg`/`tool_call`. The connector previously dropped all of these:
  - `extract_content_part` did not treat `output_text` as a text-bearing block,
    so assistant `response_item` messages flattened to empty and were skipped.
  - The `response_item` handler only read `payload.content`; tool calls/results
    carry no `content`, so they were dropped entirely.

  The `response_item` handler now dispatches on `payload.type`:
  `function_call` / `custom_tool_call` become assistant messages with a
  normalized tool invocation (name, `call_id`, and arguments decoded from the
  JSON-string `arguments` / freeform `input`, falling back to the raw string);
  `function_call_output` / `custom_tool_call_output` become first-class `tool`
  timeline messages carrying the captured output, with `call_id` preserved in
  `extra`. Encrypted `reasoning` items (no plaintext) and the legacy JSON
  format are unaffected. Verified against real `~/.codex` sessions; adds a
  checked-in modern rollout fixture plus regression tests.

  [#13]: https://github.com/Dicklesworthstone/franken_agent_detection/issues/13

---

## [0.1.3] -- 2026-03-21

Work that accumulated on `main` after the v0.1.2 tag (2026-03-02), now
published to crates.io as v0.1.3.

### New connectors

- **Copilot CLI** (`copilot_cli.rs`) -- standalone connector for `gh copilot` event logs, separate from the VS Code Copilot Chat connector. Discovers JSONL event logs in `~/.copilot/session-state/` (v2, since CLI 0.0.342) and legacy single-JSON files in `~/.copilot/history-session-state/`. Supports multiple event type naming conventions and content field names. 14 unit tests. ([ae68b95](https://github.com/Dicklesworthstone/franken_agent_detection/commit/ae68b95a3cfd6bcf9a115fb03771ae309876f0e6))
- **Kimi Code** (`kimi.rs`) -- Moonshot AI coding agent. Parses JSONL `wire.jsonl` files from `~/.kimi/sessions/<workspace-hash>/<session-uuid>/` with TurnBegin, ContentPart, and ToolCall message types. Reads workspace metadata from `state.json`. ([963a594](https://github.com/Dicklesworthstone/franken_agent_detection/commit/963a59465b8946da2f1822da6f5e9c780495db16))
- **Qwen Code** (`qwen.rs`) -- Alibaba coding agent. Parses JSON session files from `~/.qwen/tmp/<project-hash>/chats/` with user/assistant message extraction. Reads workspace metadata from `config.json`. ([963a594](https://github.com/Dicklesworthstone/franken_agent_detection/commit/963a59465b8946da2f1822da6f5e9c780495db16))

### Copilot Chat enhancements

- Expanded the existing VS Code Copilot Chat connector to also discover `~/.copilot/session-state/` and `~/.copilot/history-session-state/` paths, recognize `.jsonl` files, parse CLI event log format line-by-line, and handle legacy single-JSON session files. Added `is_cli_event_log()`, `parse_cli_event_log()`, `parse_cli_session_json()`, and `extract_cli_event_message()` helpers. 11 new tests. ([fd25ae9](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fd25ae9d6699df6db82ecee47a1764b7db404f99))

### Amp connector fixes

- Extract workspace paths from `env.initial.trees[].uri` and timestamps from the `"created"` field, fixing non-functional `--workspace` and `--days` filtering for Amp sessions. Closes [coding_agent_session_search#100](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/100). ([102b46b](https://github.com/Dicklesworthstone/franken_agent_detection/commit/102b46b597499f880418c99cfa00114f220cf5bc))
- Rework `cache_root()` to use `std::env::var` instead of `dotenvy::var`, add existence checks at each discovery step, add explicit XDG default path as a middle fallback, and return `Option<PathBuf>` so callers handle the "no Amp data" case explicitly. ([3885140](https://github.com/Dicklesworthstone/franken_agent_detection/commit/38851402dfed74cfc4f42cdfc9a467a327601d10))
- Filter out non-file URI schemes (`ssh://`, `https://`, `vscode-remote://`) that were being passed through as filesystem paths, creating invalid `PathBuf`s. ([35e2a3a](https://github.com/Dicklesworthstone/franken_agent_detection/commit/35e2a3a100f2053d22f0253f06e76af1ac30076b))

### Other fixes

- **OpenCode** -- correct SQLite column names to `time_created`/`time_updated` (matching the real v1.2+ schema). The old names caused `prepare` failures, making the connector silently fall back to flat-file scanning and miss all sessions. ([73cf7af](https://github.com/Dicklesworthstone/franken_agent_detection/commit/73cf7afac555e755cddc3e116761cfc1c75f034f))
- **Qwen** -- normalize unknown message types to `"assistant"` instead of preserving raw type strings, for forward compatibility. ([5b0eb1a](https://github.com/Dicklesworthstone/franken_agent_detection/commit/5b0eb1a7ece0c741f30b0e280d73488b8c4dd783))
- **Kimi** -- log JSONL line read errors via `tracing::debug` instead of silently continuing. ([5b0eb1a](https://github.com/Dicklesworthstone/franken_agent_detection/commit/5b0eb1a7ece0c741f30b0e280d73488b8c4dd783))

### Internal

- Additional detection helpers in connector utils. ([228ed12](https://github.com/Dicklesworthstone/franken_agent_detection/commit/228ed122fb001089fb65052d91de838089fc5dd9))
- Clippy and rustfmt cleanup across all connectors and `lib.rs` -- no behavioral changes. ([ba9e1c2](https://github.com/Dicklesworthstone/franken_agent_detection/commit/ba9e1c2aac9c0ff0fee35aec44eec8ba61a6083b))

---

## [0.1.2] -- 2026-03-02

Git tag: [`v0.1.2`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.2). Published to crates.io.

### New connectors

- **Continue** -- `continue-dev` agent detection at `~/.continue/sessions`. ([eeca45c](https://github.com/Dicklesworthstone/franken_agent_detection/commit/eeca45c086bdba2f4ffebb410517b8f2c3ab7e4f))
- **Goose** -- `goose-ai` agent detection at `~/.goose/sessions`. ([eeca45c](https://github.com/Dicklesworthstone/franken_agent_detection/commit/eeca45c086bdba2f4ffebb410517b8f2c3ab7e4f))

### OpenCode SQLite support

- OpenCode v1.2+ migrated from flat JSON files to a SQLite database (`opencode.db`). The connector now probes for SQLite first (with `OPENCODE_SQLITE_DB` env override), extracts sessions/messages/parts with robust timestamp normalization (handles Drizzle ORM TEXT or INTEGER formats), then falls back to pre-v1.2 JSON files for older installations. Deduplicates sessions across both sources. Added `dep:rusqlite` to the `opencode` feature gate. ([7c534b6](https://github.com/Dicklesworthstone/franken_agent_detection/commit/7c534b6087acc0ec3f0898c0d62ba6d07e202575))

### SSH probe path API

- New `default_probe_paths_tilde()` public function returns all known connector probe paths using `~/...` tilde notation instead of resolved home directories. Designed for SSH probe scripts where the remote home directory is unknown at build time, ensuring new connectors are automatically picked up by downstream tools like cass's `probe.rs`. ([eeca45c](https://github.com/Dicklesworthstone/franken_agent_detection/commit/eeca45c086bdba2f4ffebb410517b8f2c3ab7e4f))

### Bug fixes

- **OpenClaw** -- `detect()` now uses `detect_from_agents_root()` (which walks the `agents/<name>/sessions/` layout) instead of `franken_detection_for_connector()` (which only checks for directory existence). The old approach could report false negatives. Also fixed the hardcoded wrong path in `default_probe_paths_tilde()` that assumed a single-agent layout. Fixes [coding_agent_session_search#86](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/86). ([6ae73d5](https://github.com/Dicklesworthstone/franken_agent_detection/commit/6ae73d5f78d2800b3fd1cadec27b0db43f483817))
- **Pi-Agent** -- accept the sessions directory itself (e.g. `~/.pi/agent/sessions`) as a valid root in `scan_roots`. Previously, the `looks_like_root` check rejected it because it only looked for a child `sessions` subdir, causing the watch callback and scan_roots code path to silently skip all sessions. Closes [coding_agent_session_search#85](https://github.com/Dicklesworthstone/coding_agent_session_search/issues/85). ([b540606](https://github.com/Dicklesworthstone/franken_agent_detection/commit/b5406060c4219399ce36f77a250864f43f48e392))

---

## [0.1.1] -- 2026-02-22

Git tag: [`v0.1.1`](https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.1). First git-tagged release.

### Connector infrastructure

- Introduced modular `src/connectors/` architecture with feature-gated dependencies. Feature groups: `connectors` (base), `chatgpt`, `cursor`, `all-connectors`. Each connector can be compiled independently without pulling unnecessary dependencies. ([0bc91d6](https://github.com/Dicklesworthstone/franken_agent_detection/commit/0bc91d6f4b45a0664ead3eef0697955d199bfc1b))
- Shared utilities: `path_trie.rs` (prefix tree for path matching), `scan.rs` (directory walking), `utils.rs` (common helpers), `workspace_cache.rs` (workspace resolution cache). ([0bc91d6](https://github.com/Dicklesworthstone/franken_agent_detection/commit/0bc91d6f4b45a0664ead3eef0697955d199bfc1b))
- Shared type definitions in `src/types.rs` used across all connectors. ([0bc91d6](https://github.com/Dicklesworthstone/franken_agent_detection/commit/0bc91d6f4b45a0664ead3eef0697955d199bfc1b))
- Centralized `get_connector_factories()` registry for instantiating all compiled connectors without hardcoding the list. ([96d8014](https://github.com/Dicklesworthstone/franken_agent_detection/commit/96d80142872d38810587702ef12881674567a2d8))

### New connectors (full session parsing implementations)

- **Aider** (`aider.rs`) -- parses `.aider.chat.history.md` markdown-based session logs with quote-prefix stripping and chat history extraction. ([da0cd9d](https://github.com/Dicklesworthstone/franken_agent_detection/commit/da0cd9de368193d98f691ba653e3088ac91a2d1d), [cb7bb8b](https://github.com/Dicklesworthstone/franken_agent_detection/commit/cb7bb8b1b3c901af97422f55bff54ea42b9af31c))
- **Amp** (`amp.rs`) -- Sourcegraph AMP; scans `XDG_DATA_HOME/amp` and VS Code `globalStorage` for session files, supports JSONL log format with tool calls and thinking blocks. ([11bf51f](https://github.com/Dicklesworthstone/franken_agent_detection/commit/11bf51fce6cb345ddd2959a3cc5516945b9c5976))
- **ChatGPT** (`chatgpt.rs`) -- OpenAI ChatGPT conversation exports supporting both JSON export format and API-style conversation logs with tool use and image inputs. ([c5832f7](https://github.com/Dicklesworthstone/franken_agent_detection/commit/c5832f7d4956a14913508b46c3284236be6f5cb9))
- **Claude Code** (`claude_code.rs`) -- session parser migrated from `coding_agent_session_search`. ([2d93ded](https://github.com/Dicklesworthstone/franken_agent_detection/commit/2d93dede03f909386b5b8a72b2a1366a9945ce73))
- **Cline/Roo-Cline** (`cline.rs`) -- discovers sessions in VS Code and Cursor `globalStorage` directories, handles `settings.json` and task-based conversation format with API request metadata. ([11bf51f](https://github.com/Dicklesworthstone/franken_agent_detection/commit/11bf51fce6cb345ddd2959a3cc5516945b9c5976))
- **Codex** (`codex.rs`) -- ingests OpenAI Codex CLI session logs. ([96d8014](https://github.com/Dicklesworthstone/franken_agent_detection/commit/96d80142872d38810587702ef12881674567a2d8))
- **Copilot Chat** (`copilot.rs`) -- GitHub Copilot Chat for VS Code; parses `conversations.json` and individual session files with turn-based request/response format, also checks `gh-copilot` CLI history. ([11bf51f](https://github.com/Dicklesworthstone/franken_agent_detection/commit/11bf51fce6cb345ddd2959a3cc5516945b9c5976))
- **Cursor** (`cursor.rs`) -- reads Cursor IDE `state.vscdb` SQLite databases; feature-gated behind `cursor` with `urlencoding` dependency. ([96d8014](https://github.com/Dicklesworthstone/franken_agent_detection/commit/96d80142872d38810587702ef12881674567a2d8))
- **Factory Droid** (`factory.rs`) -- reads `~/.factory/sessions/` JSONL files, decodes workspace path slugs, extracts `settings.json` metadata. ([11bf51f](https://github.com/Dicklesworthstone/franken_agent_detection/commit/11bf51fce6cb345ddd2959a3cc5516945b9c5976))
- **Gemini** (`gemini.rs`) -- simplified detection logic by removing redundant path probing in favor of the shared `franken_detection` helper. ([11bf51f](https://github.com/Dicklesworthstone/franken_agent_detection/commit/11bf51fce6cb345ddd2959a3cc5516945b9c5976), [c5832f7](https://github.com/Dicklesworthstone/franken_agent_detection/commit/c5832f7d4956a14913508b46c3284236be6f5cb9))
- **OpenClaw** (`openclaw.rs`) -- JSONL session log ingestion at `~/.openclaw/agents/` with discriminated-union line format (session, message, model_change, thinking_level_change types). ([2920985](https://github.com/Dicklesworthstone/franken_agent_detection/commit/292098525a12711108801213fac7a94fa42a875a))
- **OpenCode** (`opencode.rs`) -- parses OpenCode session files. ([96d8014](https://github.com/Dicklesworthstone/franken_agent_detection/commit/96d80142872d38810587702ef12881674567a2d8))
- **Pi-Agent** (`pi_agent.rs`) -- scans `~/.pi/agent/sessions/` for timestamped JSONL files, handles `TextContent`/`ThinkingContent` message arrays and model/thinking-level change events. ([11bf51f](https://github.com/Dicklesworthstone/franken_agent_detection/commit/11bf51fce6cb345ddd2959a3cc5516945b9c5976))
- **Vibe** (`vibe.rs`) -- included as part of the initial connector infrastructure. ([0bc91d6](https://github.com/Dicklesworthstone/franken_agent_detection/commit/0bc91d6f4b45a0664ead3eef0697955d199bfc1b))
- **ClawdBot** (`clawdbot.rs`) -- included as part of the initial connector infrastructure. ([0bc91d6](https://github.com/Dicklesworthstone/franken_agent_detection/commit/0bc91d6f4b45a0664ead3eef0697955d199bfc1b))

### Detection registry expansion

- Added aider, amp, chatgpt, clawdbot, openclaw, pi_agent, and vibe to `KNOWN_CONNECTORS` with alias resolution (e.g. `aider-cli` -> `aider`, `amp-cli` -> `amp`, `chatgpt-desktop`/`chat-gpt` -> `chatgpt`) and cross-platform default probe roots. ([4ca7d98](https://github.com/Dicklesworthstone/franken_agent_detection/commit/4ca7d98a4c4adf03ac933a8c818ab9c1a84e5f9f))

### Environment variable overrides

- `CASS_AIDER_DATA_ROOT`, `CODEX_HOME`, `PI_CODING_AGENT_DIR` environment variables redirect detection to custom data directories. New `cwd_join()` helper constructs probe paths rooted at the current working directory for per-project marker detection (e.g. `.aider.chat.history.md` in the project root). ([a933965](https://github.com/Dicklesworthstone/franken_agent_detection/commit/a933965f48e94bef6d1c391c85d981850bbaead4))

### Token extraction

- New `token_extraction.rs` module with `ExtractedTokenUsage`, `ModelInfo`, `TokenDataSource` types. Provider-specific extractors for Claude Code and Codex sessions, a unified `extract_tokens_for_agent` dispatcher, heuristic `estimate_tokens_from_content`, and `normalize_model` for canonicalizing model name strings. ([7a731a0](https://github.com/Dicklesworthstone/franken_agent_detection/commit/7a731a000b3dfd6ac9212a587c9a793b26921aac))

### Probe path refinements

- Narrowed codex probe from `.codex` to `.codex/sessions` and pi_agent from `.pi/agent` to `.pi/agent/sessions` to reduce false positives. ([a933965](https://github.com/Dicklesworthstone/franken_agent_detection/commit/a933965f48e94bef6d1c391c85d981850bbaead4))

### Packaging

- Pinned all wildcard dependency versions to proper semver ranges, as crates.io rejects wildcard constraints. ([98f296c](https://github.com/Dicklesworthstone/franken_agent_detection/commit/98f296ca097085729642f7c234435bc5908b68d9))

---

## [0.1.0] -- 2026-02-15

Initial public release. No git tag. Published to crates.io on 2026-02-16 (UTC).

### Core detection API

- `detect_installed_agents()` -- run filesystem probes and produce a full report. ([fa960bc](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fa960bcdc294c9f7e16eafc5cbaf43b972c95eab))
- `AgentDetectOptions` -- control connector filtering (`only_connectors`) and override roots (`root_overrides`). ([fa960bc](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fa960bcdc294c9f7e16eafc5cbaf43b972c95eab))
- `AgentDetectRootOverride` -- per-connector custom probe root for deterministic testing in CI. ([fa960bc](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fa960bcdc294c9f7e16eafc5cbaf43b972c95eab))
- `InstalledAgentDetectionReport` -- stable JSON-serializable report with `format_version` for downstream tooling and snapshot tests. ([fa960bc](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fa960bcdc294c9f7e16eafc5cbaf43b972c95eab))
- `AgentDetectError` -- `UnknownConnectors` and feature-related errors. ([fa960bc](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fa960bcdc294c9f7e16eafc5cbaf43b972c95eab))

### Design properties

- Synchronous, runtime-neutral API (no tokio or async runtime required).
- Local filesystem probing only (no network access).
- Deterministic fixture mode via `root_overrides` with temp directories.
- Canonical slug normalization (e.g. `claude-code` -> `claude`, `codex-cli` -> `codex`).
- Explicit `UnknownConnectors` errors for unrecognized slugs.

### Initial connector registry (detection only, no session parsing)

- 9 connectors: `claude`, `cline`, `codex`, `cursor`, `factory`, `gemini`, `github-copilot`, `opencode`, `windsurf`.
- Cross-platform default probe roots: macOS `Library/Application Support`, Linux `~/.config` / `~/.local/share`, Windows `AppData/Roaming`.

### Project scaffolding

- CI workflow (GitHub Actions) and release workflow. ([fa960bc](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fa960bcdc294c9f7e16eafc5cbaf43b972c95eab))
- MIT license. ([fa960bc](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fa960bcdc294c9f7e16eafc5cbaf43b972c95eab))
- README with usage examples, API reference, troubleshooting guide, and FAQ. ([fa960bc](https://github.com/Dicklesworthstone/franken_agent_detection/commit/fa960bcdc294c9f7e16eafc5cbaf43b972c95eab), [ac56a11](https://github.com/Dicklesworthstone/franken_agent_detection/commit/ac56a11dc9b3652e2ae8adcda7b60ee46bdffc78))

---

## Connector coverage timeline

| Version | Connectors added | Cumulative |
|---------|-----------------|------------|
| 0.1.0 | claude, cline, codex, cursor, factory, gemini, github-copilot, opencode, windsurf | 9 |
| 0.1.1 | aider, amp, chatgpt, clawdbot, openclaw, pi_agent, vibe | 16 |
| 0.1.2 | continue, goose | 18 |
| 0.1.3 | copilot_cli, kimi, qwen | 21 |
| 0.1.10 | grok, muse, kimi-current-layout, pi_agent omp | (plus VS Code native Copilot store on Unreleased) |

> Note: The `github-copilot` connector (VS Code Copilot Chat) was in the
> detection registry since v0.1.0; the full session-parsing implementation
> (`copilot.rs`) was added in v0.1.1, and the separate `copilot_cli` connector
> for `gh copilot` CLI event logs arrived in v0.1.3. VS Code's native Copilot
> chat-session store landed after `v0.1.10` (Unreleased, issue #16).

> `v0.1.4`–`v0.1.7` exist as GitHub Releases (2026-05-16 / 2026-05-17) and are
> listed above in the Release-vs-tag note. They are not reconstructed as
> capability-wave sections in this file.

[Unreleased]: https://github.com/Dicklesworthstone/franken_agent_detection/compare/v0.3.11...HEAD
[0.3.0]: https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.3.0
[0.1.10]: https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.10
[0.1.9]: https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.9
[0.1.7]: https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.7
[0.1.6]: https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.6
[0.1.5]: https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.5
[0.1.4]: https://github.com/Dicklesworthstone/franken_agent_detection/releases/tag/v0.1.4
[0.1.3]: https://github.com/Dicklesworthstone/franken_agent_detection/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/Dicklesworthstone/franken_agent_detection/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/Dicklesworthstone/franken_agent_detection/compare/fa960bcdc294c9f7e16eafc5cbaf43b972c95eab...v0.1.1
[0.1.0]: https://github.com/Dicklesworthstone/franken_agent_detection/commit/fa960bcdc294c9f7e16eafc5cbaf43b972c95eab
