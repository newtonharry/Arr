# Working on Arr

Notes for anyone (person or coding agent) changing this repository.

## The MCP server keeps parity with Arr

People use Arr from the web app and from an AI assistant through the MCP server
(`src/mcp.rs`, described in [docs/MCP.md](docs/MCP.md)). Both must be able to do the same
things. A capability that ships in the API or the web app ships in MCP in the same change.

- **Every user-facing route has an MCP tool, or is listed as web-only on purpose.** The parity
  table in `src/mcp.rs` maps each `/api/v1` route the web app or a person can use to the tool
  that covers it, or to a stated reason it is web-only. The parity test fails when a route is
  added without an entry, so adding a route means adding its tool (or its reason) in the same
  pull request.
  - The table is `PARITY` in `src/mcp.rs`; the test is `tests/mcp_parity.rs`. It reads the
    routes from the real router (`api::route_paths`, the list the router is built from), the
    paths the web app calls from `src/webapp/app.js`, and the registered tools.
  - A tool lives in `src/mcp/web.rs` (or `src/mcp.rs` for the original eight). Add its row
    to docs/MCP.md and a test that drives it.
  - An entry is `Tool(name)`, `WebOnly(reason)` or `Operator(reason)`. `Operator` is for
    routes only the person who runs the server or automation uses (probes, setup,
    diagnostics, plans); the web app and the household never use them.
- **Web-only is for things that make no sense in a chat**: the web app's own sign-in and
  session, push-notification keys and subscriptions, installing an update, and changing
  server settings. A feature is not web-only because it is new, hard, or risky.
- **Same rules in both places.** A tool goes through the same route as the web app, so it gets
  the same checks: confirmations (a sport copy with a caution, a delete), refusals, and what is
  never shown (for sport: scores, results and release names; anywhere: links, magnets, hashes
  and secrets). A tool never bypasses a check the web app relies on.
- **Destructive tools say so.** A tool that deletes or cannot be undone tells the assistant, in
  its description, to confirm the exact scope with the person first. It is built so the
  scope it acts on is the scope that was previewed.
- **Documented and tested.** Each tool gets a row in docs/MCP.md and a test that drives it
  against the real router.

## Checking a change

The whole suite compiles about 40 test programs and takes several minutes of every core, so:

- **While you work, run what covers the code you touched.** A name filter keeps it short, and
  naming the program keeps the others from being built:
  `cargo test --locked --lib downloads::` or `cargo test --locked --test packs`. A bare
  `--lib` also runs the long sport tests. Most modules have unit
  tests too: run `cargo test --locked --lib <module>::` as a command of its own, because a name
  filter applies to every program in the command.

  | You changed | Run |
  |---|---|
  | `src/downloads.rs`, `src/trash.rs` | `--test cleanup --test failures --test packs --test delete --test dead_magnets --test execution --test links --test live_status` |
  | `src/embedded.rs` | `--test embedded --test embedded_process --test embedded_parent_review` |
  | `src/ingest.rs`, `src/probe.rs`, `src/scan.rs` | `--test ingest --test sport_get --test sport_review1 --test sport_review2 --test library --test repairs --test execution --test live_status` |
  | `src/rss.rs`, `src/indexer.rs`, `src/search.rs` | `--test rss --test links --test decisions --test plans --test standalone` |
  | `src/sport/` | `--test sport --test sport_copies --test sport_get --test sport_scanner --test sport_review1 --test sport_review2` |
  | `src/api.rs`, `src/api/` | `--test api --test mcp_parity`, and the program for that feature |
  | `src/webapp.rs`, `src/webapp/`, `src/push.rs` | `--test webapp --test title_pages --test mcp_parity` |
  | `src/mcp.rs`, `src/mcp/`, `src/oauth.rs` | `--test mcp --test mcp_parity --test mcp_parent_review --test oauth --test standalone` |
  | `src/wizard.rs`, `src/wizard/`, `src/setup.rs`, `src/set.rs`, `src/config.rs` | `--test wizard --test standalone --test set --test upgrade` |
  | `src/metadata.rs`, `src/plex.rs` | `--test plex_movies --test people --test library` |
  | `src/store.rs` | `--test store --test upgrade`, and the programs for what uses the table |

- **Run everything once before the first review and once on the final commit**, not after every
  edit: `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings` and
  `cargo test --locked`. CI runs it all again on Linux, and all but the formatting on Windows.
- **On a computer with 8 GB of memory or less**, a full build can use all of it. These keep it
  near 3 GB and make the `target` folder much smaller, at the cost of line numbers in backtraces:

  ```sh
  export CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
  ```

  Run one build at a time. On Linux with systemd,
  `systemd-run --user --scope -p MemoryMax=3400M cargo test --locked --no-run` stops a build that
  grows too big before the system has to stop something else.
- **Each checkout fills its own `target` folder** (4 to 8 GB). Delete it when you're done with the
  checkout. Don't point two branches at one `target` at the same time: they rebuild each
  other's work.

## Other rules

- This is a public repository: no IP addresses, user names, host names, or personal or local
  paths in code, tests, docs or commit messages.
- Movies and series must keep working exactly as before when a new kind of media (such as
  sport) is added; give every new `MediaId` arm an explicit branch.
- Results and scores are never shown for sport (no spoilers).
- CI pins the Rust toolchain (see `.github/workflows`); run `cargo fmt`, `cargo clippy` and
  `cargo test` on it before asking for review. Windows is built in CI, so keep Unix-only code
  behind `cfg(unix)`.
- Lints are set in `Cargo.toml` (`[lints.clippy]`), and CI runs
  `cargo clippy --all-targets --locked -- -D warnings`, so any warning fails the build. Fix
  what a lint finds. Where a lint is wrong for one spot, put
  `#[expect(clippy::name, reason = "...")]` on that spot, never a bare `allow`. Code that
  changes with a feature (`test-client` adds a `Client` variant) can't carry an `expect`
  that holds both ways: write it so it is right either way (an `if let` instead of a `match`
  ending in `_`).
