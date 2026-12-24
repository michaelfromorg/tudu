# tudu

Keep the `TODO` comments in your codebase in sync with your issue tracker.

`tudu` scans source files for structured `TODO(...)` comments, validates the
referenced issues against your tracker (Notion, GitHub, GitLab, Jira, or
Linear), and optionally reconciles them bidirectionally, creating issues from
code, updating tracker state, and producing safe, reviewable patches.

- **Validate by default.** `tudu scan` is read-only and exits non-zero on
  closed, unknown, or malformed tracked TODOs, so it drops straight into CI.
- **Opt-in two-way sync.** Flip to `tudu sync` and nothing is written without
  `--apply`; by default you get unified diffs under `.tudu/patches/`.
- **50+ languages.** The language registry covers `//`, `#`, `--`, `;`, `%`,
  `(* *)`, `{- -}`, `""" """`, `<!-- -->`, `=begin/=end`, and more.
- **Stable anchors.** Each TODO is anchored by an xxhash of its surrounding
  context. When a tracked reference disappears, the anchor tells a removed
  TODO (which may close the issue) from one whose reference was edited or
  broken in place (which only warns), even across file renames.
- **No surprises.** Legacy `TODO TASK-123:` and plain `TODO:` comments are
  recognized but never rewritten unless you ask.

> Status: work in progress / learning project. The scanner, parser, providers,
> sync engine, and CLI are functional; the tool is not yet packaged for
> Homebrew or containers.

---

## Table of contents

- [Install](#install)
- [Quickstart](#quickstart)
- [Comment syntax](#comment-syntax)
- [Configuration](#configuration)
- [Providers](#providers)
- [Commands](#commands)
- [CI examples](#ci-examples)
- [Performance](#performance)
- [Testing](#testing)
- [Architecture](#architecture)
- [License](#license)

---

## Install

From source (a Rust toolchain is required):

```sh
git clone https://github.com/michaelfromorg/tudu
cd tudu/tudu
cargo install --path .
```

`tudu` is a single self-contained binary (TLS via rustls, so no system OpenSSL
is needed). It trusts the system's certificate store, so a minimal container
needs a CA bundle such as `ca-certificates`. Put it on your `PATH` and you're
done.

Run from the checkout without installing:

```sh
cargo run -- scan .
```

---

## Quickstart

```sh
# 1. From a repository root, list every TODO/FIXME comment.
tudu scan

# 2. Add a .tudu.yaml (see Configuration) and validate tracked TODOs.
tudu scan --verbose

# 3. Plan a sync without touching anything.
tudu sync --dry-run

# 4. Apply the planned edits and tracker updates.
tudu sync --apply
```

`scan` exits `0` when everything is clean and non-zero when it finds malformed
TODOs or tracked references that are closed/unknown, so it works as a CI gate.

---

## Comment syntax

### Canonical form

```
TODO(<ref>[, attributes...]): human-friendly comment
```

### References

| Form | Meaning | Example |
| --- | --- | --- |
| `gh:org/repo#1234` | GitHub qualified | `TODO(gh:org/repo#1234):` |
| `gl:group/proj#77` | GitLab qualified | `TODO(gl:group/proj#77):` |
| `jira:PROJ-456` | Jira qualified | `TODO(jira:PROJ-456):` |
| `nt:PAGE_ID` | Notion page qualified | `TODO(nt:abc123):` |
| `lin:LIN-123` | Linear qualified | `TODO(lin:LIN-123):` |
| `TASK-123` | Shorthand (routed by prefix/config) | `TODO(TASK-123):` |
| `#1234` | Project-local shorthand (via origin) | `TODO(#1234):` |
| `new` / `new="title"` | File a new issue | `TODO(new="Add retry"): ...` |
| _(none)_ | Untracked (reported, never synced) | `TODO: fix this` |
| `(person)` | Untracked (not a valid ID) | `TODO(alice): review` |

### Attributes

Attributes are comma-separated inside the parentheses, after the reference.
An untracked TODO can start with them (`TODO(labels=perf): ...`); `tudu file`
keeps them and puts the new ID in front.

| Attribute | Form | Example |
| --- | --- | --- |
| `bidir` / `one_way` | flag | `TODO(TASK-1, bidir):` |
| `labels` | comma list | `labels=perf,cleanup` |
| `assignee` | user; see below | `assignee=@alice` |
| `due` | date (YYYY-MM-DD) | `due=2025-09-01` |
| `close_on_delete` | flag or `true`/`false`; beats the run-wide policy | `close_on_delete=true` |
| `status` | text (quoted ok) | `status="In Progress"` |
| `section` | text (quoted ok); added to the issue description | `section="parser"` |
| `db` | Notion database alias | `db=tasks` |
| `prop.<Name>` | Notion property or Jira field override | `prop.priority=high` |

`assignee` names a user the way the tracker shows them, and tudu looks up the ID
the tracker needs; a native ID also works:

| Tracker | `assignee` matches |
| --- | --- |
| GitHub | login |
| GitLab | username |
| Jira | display name or email, among users assignable in the project |
| Linear | display name, full name or email, among the team's members |
| Notion (`people` property) | name or email |

`scan` reports a `due` that is not a real date, or a `close_on_delete` other
than `true`/`false`, as a malformed TODO.

Issues filed on GitHub, GitLab, Jira, and Linear get a description linking
back to the TODO's `path:line` (a web link when `origin` is known); Notion
records it in `location_property`.

Quoted values may contain commas and spaces: `section="a,b,c"` is a single text
value, not a list.

### Legacy and untracked forms

- `TODO TASK-123:` (no parens, space-separated) is recognized as tracked.
- `FIXME` is treated identically to `TODO` for every form above.
- Plain `TODO:` and `TODO(person):` are untracked, reported but never synced.
- Markers match case-insensitively (`todo`, `Todo`, `TODO` all work); ID
  prefixes are uppercase by default (`scan.match_case_insensitive` relaxes this).

### Examples

```rust
// Rust
// TODO(TASK-1234, bidir, labels=parser): rewrite tokenizer for streaming
// TODO: optimize this loop  // Untracked — won't sync
```

```python
# Python
# TODO(TASK-9, due=2025-10-01): account for leap seconds in scheduler
```

```html
<!-- TODO(TASK-333): HTML style comment -->
```

---

## Configuration

`tudu` looks for `.tudu.yaml` at the base path (the scanned directory, or
`--basepath`). It is optional: without it, `scan` reports TODOs without
validating them. A commented example lives at [`tudu/.tudu.yaml`](tudu/.tudu.yaml).

```yaml
origin: github.com/org/repo # optional: derived from the `origin` git remote
issue_tracker: notion       # notion | github | gitlab | jira | linear
mode: validate              # validate | sync

scan:
  ignore:
    - target/
    - vendor/**
  include:
    - "**/*"
  match_case_insensitive: false

providers:
  notion:
    type: notion
    databases:
      tasks:
        database_id: "25dc4188fa0e806c9dd1f4e7327751c5"
        prefix: TASK
        status_property: Status
        location_property: Location
        done_statuses: ["Done", "Resolved"]
    default_database: tasks

sync:
  default_direction: one_way   # one_way | bidir
  create_on_missing: false
  close_on_todo_delete: ask     # ask | never | always
  update_from: none             # none | issue | comment
  closed_issue_action: annotate # annotate | remove
  patch_dir: .tudu/patches
  state_file: .tudu/state.json
  anchor_context_lines: 3

auth:
  type: apitoken               # apitoken | none
  tokens_cache: ~/.tudu/authtokens.yaml

output:
  format: standard             # standard | json
  verbose: false
```

### Origin and `#1234` shorthand

`origin` (`host/path`) is read from `.tudu.yaml`, or derived from the
repository's `origin` git remote when omitted. It fills in GitHub `owner`/`repo`
and GitLab `project` when those are left out, and decides where `#1234`
shorthand goes: `issue_tracker: github|gitlab` wins, otherwise a `github.*` or
`gitlab.*` origin host picks the provider.

### Tokens

Tokens are resolved in this order for each provider:

1. The `token:` field in `.tudu.yaml` (avoid committing secrets).
2. Provider-specific environment variables (recommended).
3. `TUDU_AUTH_TOKEN` (a single override for CI).
4. The token cache at `auth.tokens_cache` (default `~/.tudu/authtokens.yaml`),
   keyed by the provider's name in `.tudu.yaml`.

`auth.type: none` sends no credentials at all, even if a token is set, so
`scan` can validate references against public GitHub or GitLab projects
(GitHub allows 60 unauthenticated requests an hour). Notion, Jira and Linear
have no anonymous access and are rejected with this setting.

| Provider | Environment variable(s) |
| --- | --- |
| Notion | `NOTION_TOKEN` |
| GitHub | `GITHUB_TOKEN` |
| GitLab | `GITLAB_TOKEN` |
| Jira | `JIRA_TOKEN` or `JIRA_API_TOKEN` (+ `JIRA_EMAIL` when `email:` is unset) |
| Linear | `LINEAR_API_KEY` |

Store a token in the cache once instead of exporting it in every shell:

```sh
printenv NOTION_TOKEN | tudu auth set notion
tudu auth remove notion
```

The cache file is written owner-only (`0600`, in a `0700` directory on first
creation).

### Ignore files

- `.gitignore` is respected via the `ignore` crate.
- `.tuduignore` adds project-local ignore rules.
- `scan.ignore` globs in `.tudu.yaml` apply on top of both.
- `scan.include` is an optional allowlist; when non-empty, only matching files
  are scanned (ignored files stay excluded even if they match an include).

---

## Providers

### Notion (multi-database)

Notion supports any number of databases, each with its own prefix and property
mapping. TODOs are routed to the correct database by prefix match.

```yaml
providers:
  notion:
    type: notion
    databases:
      tasks:
        database_id: "aaa..."
        prefix: TASK
        id_property: ID
        title_property: Name
        status_property: Status
        labels_property: Labels
        assignee_property: Assignee
        assignee_property_type: people   # people | rich_text
        due_property: Due
        done_statuses: ["Done", "Resolved"]
      bugs:
        database_id: "bbb..."
        prefix: BUG
        status_property: State
        done_statuses: ["Fixed", "Won't Fix"]
    default_database: tasks
```

- `tudu file --db tasks` files untracked TODOs into the `tasks` database and
  rewrites them with the new ID.
- `prop.<Name>=value` attributes map to arbitrary Notion properties.

### GitHub

```yaml
providers:
  github:
    type: github
    owner: org    # optional: defaults to the owner in `origin`
    repo: repo    # optional: defaults to the repo in `origin`
```

Reference forms: `gh:org/repo#1234`, `#1234` (via `origin`).

### GitLab

```yaml
providers:
  gitlab:
    type: gitlab
    project: group/proj   # numeric ID or "group/project"; defaults to `origin`
```

Reference forms: `gl:group/proj#77`, `#77` (via `origin`).

### Jira

```yaml
providers:
  jira:
    type: jira
    server: "https://example.atlassian.net"
    project: PROJ
```

Auth uses basic auth with `JIRA_EMAIL` + `JIRA_API_TOKEN`. Reference forms:
`jira:PROJ-456`, `PROJ-456` (shorthand via `issue_tracker: jira`).

### Linear

```yaml
providers:
  linear:
    type: linear
    team: ENG   # team key or UUID
```

Reference forms: `lin:LIN-123`, `LIN-123` (shorthand via `issue_tracker: linear`).

`labels`, `assignee` (display name, full name or email) and `status` take the
names you see in Linear; tudu looks them up in the issue's team, case-insensitively.

---

## Commands

```
tudu scan [PATH] [--format json|standard] [--verbose] [--config FILE] [--basepath DIR]
tudu sync [PATH] [--dry-run] [--apply] [--update-from SOURCE] [--close-on-todo-delete POLICY]
          [--yes] [--create-on-missing[=BOOL]] [--bidir-default[=BOOL]] [flags]
tudu file [PATH] [--db NAME] [--interactive] [--apply] [flags]
tudu link --id REF --file PATH --line N [--config FILE] [--basepath DIR] -- "comment text"
tudu status [PATH] [--since DATE] [flags]
tudu auth set|remove PROVIDER [--config FILE] [--basepath DIR]
```

Common flags (available on most subcommands): `--config FILE`,
`--basepath DIR`, `--format json|standard`, `--verbose`. Availability is
noted per command below; `--format` and `--verbose` apply to `scan`, `sync`,
`file`, and `status`.

### `tudu scan`

Lists every TODO/FIXME comment (tracked and untracked) and validates tracked
references against configured providers. Exits non-zero on malformed TODOs or
closed/unknown tracked references.

```sh
tudu scan src/
tudu scan --format json | jq .
tudu scan --verbose
```

### `tudu sync`

Reconciles tracked TODOs with the tracker. `--dry-run` (the default) plans
changes and writes unified diffs to `.tudu/patches/`; `--apply` edits files in
place and posts tracker updates.

```sh
tudu sync --dry-run
tudu sync --apply
tudu sync --update-from comment --close-on-todo-delete always
tudu sync --apply --create-on-missing --bidir-default
```

When sync closes an issue because its TODO was removed, it also comments on
the issue with the TODO's last location and the current commit, so the close
is explained in the tracker.

With `close_on_todo_delete: ask`, `--apply` asks before closing each issue
whose TODO was removed when run in a terminal; `--yes` approves them all. In
CI (no terminal) the closes are reported as pending decisions and skipped.

### `tudu file`

Files untracked `TODO:` comments as issues and rewrites them with the new ID.
Batch mode is the default; `--interactive` prompts per TODO. `--apply` is
required to create issues and edit files.

```sh
tudu file --db tasks --apply
tudu file --interactive
```

### `tudu link`

Add or update a tracked TODO at a specific file/line location.

```sh
tudu link --id TASK-321 --file src/lib.rs --line 120 -- "Refactor allocator"
```

When `.tudu.yaml` (from `--config`, or `--basepath`/the current directory)
configures providers, the reference must route to one of them, so a typo
fails before the file is touched. `link` writes in place: you named the exact
location.

### `tudu status`

Report drift between TODOs and the tracker since a date (read-only).

```sh
tudu status --since 2025-08-01
tudu status --format json
```

### Output formats

Standard (human-readable):

```
ERROR: Malformed TODO
src/main.ts:17: // TODO(): missing ref; expected TODO(<ref>):
ERROR: Issue doesn't exist
src/parser.rs:42: // TODO(gh:org/repo#999999): …
```

JSON (machine-readable, stdout only):

```json
[
  {"type":"Malformed TODO","filename":"src/main.ts","line":17,"message":"Expected TODO(<ref>):"},
  {"type":"Issue doesn't exist","filename":"src/parser.rs","line":42,"metadata":{"ref":"gh:org/repo#999999"}}
]
```

In JSON mode, stdout carries only the JSON array; diagnostics go to stderr.

---

## CI examples

### GitHub Actions

```yaml
name: tudu
on: [push, pull_request]

jobs:
  validate:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
      - run: cargo install --path tudu

      - name: Validate tracked TODOs
        env:
          NOTION_TOKEN: ${{ secrets.NOTION_TOKEN }}
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
        run: tudu scan --format json | tee tudu-report.json

      - name: Plan sync (no writes)
        run: tudu sync --dry-run || true

      - name: Upload patches and report
        if: always()
        uses: actions/upload-artifact@v4
        with:
          name: tudu-artifacts
          path: |
            tudu-report.json
            .tudu/patches/*.diff
```

### GitLab CI

```yaml
tudu:validate:
  image: rust:latest
  script:
    - cargo install --path tudu
    - tudu scan --format json > tudu-report.json
    - tudu sync --dry-run || true
  artifacts:
    when: always
    paths:
      - tudu-report.json
      - .tudu/patches/
```

### Exit codes

- `0` — clean scan, no malformed TODOs and no invalid tracked references.
- non-zero — malformed TODOs, closed/unknown tracked references, or a runtime
  error (missing path, bad config, provider failure).

---

## Performance

The scanner walks files in parallel with the `ignore` crate and reads each file
once. Tracker lookups dominate a run's time, so in `mode: sync` scan remembers
each open issue's `ETag` in `.tudu/state.json` and revalidates it with a
conditional request next time. GitHub answers `304 Not Modified` for an
unchanged issue, which costs no rate limit when tudu has a token (with
`auth.type: none` the 304 still counts). Notion sends ETags too but always
answers in full, so there the revalidation saves nothing. Targets from the PRD, verified by
`tests/benchmarks.rs`:

| Scenario | Target | Measured |
| --- | --- | --- |
| Cold scan, ~100k LOC | < 60s | well under 1s on commodity hardware |
| Repeated scan | < 10s | well under 1s |

Run the benchmarks yourself:

```sh
cargo test --test benchmarks -- --nocapture
```

---

## Testing

```sh
cargo test          # full suite (unit, integration, snapshot)
cargo clippy --all-targets -- -D warnings
cargo fmt -- --check
```

The suite is fully deterministic and environment-independent:

- Provider tests use `wiremock` HTTP mocks matching real API shapes; no real
  tokens or network calls are required.
- CLI tests use `assert_cmd` and `insta` snapshots.
- No test reads or writes outside its temp directory.

---

## Architecture

```
tudu/src/
├── main.rs        # Entry point, tracing setup, delegates to cli
├── cli.rs         # clap subcommands (scan, sync, file, link, status)
├── config.rs      # .tudu.yaml parsing
├── error.rs       # TuduError (thiserror)
├── output.rs      # Output formatting (standard + JSON)
├── scanner/       # File walker, 50+ language registry, comment extraction
├── parser/        # TODO grammar, references, attributes
├── anchor.rs      # Context hashing (xxhash), relocation heuristics
├── providers/     # IssueProvider trait + Notion, GitHub, GitLab, Jira, Linear
├── reconciler.rs  # Drift detection, conflict resolution, action plan
├── writer.rs      # Unified diff generation, in-place editing
├── state.rs       # .tudu/state.json management
├── sync.rs        # sync command orchestration
├── link.rs        # link command orchestration
└── status.rs      # status command orchestration
```

Data flow:

```
Scan files → Extract comments → Parse TODOs → Validate against providers
           → Reconcile (compute plan) → Write (patches or in-place) → Persist state
```

See [`docs/PRD.md`](docs/PRD.md) and [`docs/RFC.md`](docs/RFC.md) for the full
design and [`tudu/src/lib.rs`](tudu/src/lib.rs) for the public API surface.

---

## License

MIT — see [LICENSE](LICENSE).
