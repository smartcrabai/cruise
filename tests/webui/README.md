# Responsive WebUI executable specifications

The Quint approval browser contract (`node tests/webui/quint-review.mjs`) also
needs `bun install --cwd tests/formal --frozen-lockfile --ignore-scripts`. It runs the actual
daemon, Chromium, pinned Quint, and PNG renderer; a deterministic command
produces the synthetic model without a provider. It covers session navigation
and operations during review, image reattachment,
approve, reject, revise, stale preview, and flag-off. CI uploads its screenshots.

`node tests/webui/quint-recovery.mjs` has the same requirements plus Python 3 for a
terminal. It covers recovery from final-check mismatches: code fixes, a proposed model,
a rejected one, used-up rounds answered from the CLI and the WebUI, "Fix the model"
during a fix and a check, restarts, and sessions failed by an older version. A local
bare repository and a stand-in `gh` prove that nothing is published before the check
passes. Name scenarios to run only those, for example `quint-recovery.mjs rounds during`.

## Manager browser workflow

From the repository root, install the pinned Playwright package and Chromium, build the production daemon, then run:

```sh
bun install --cwd tests/webui --frozen-lockfile --ignore-scripts
tests/webui/node_modules/.bin/playwright install chromium
cargo +1.99.1 build --locked --all-features --bin cruise-runtime
node tests/webui/manager.mjs
```

On Linux, use `playwright install --with-deps chromium` if Chromium system dependencies are missing. `WEBUI_BDD_BIN` selects a prebuilt runtime. The scenario uses authenticated Chromium, the production WebUI and coordinator, disposable HOME/XDG directories, and a local Git repository. It seeds the Manager conversation and frozen proposal, then checks repository navigation, explicit approval with the displayed proposal ID and revision, live arrival and submission of an actual managed Option with text input, the failed attempt rendered after the answer, and navigation from the read-only child back to its Manager repository. The local command workflow deliberately fails before publication. The managed Option flow does not require an SDK provider. The later conversation submission runs without provider credentials and checks that the new turn is saved as interrupted. The scenario uses no mocked HTTP responses or remote Git operations. This exercises the Option path rather than Ask: a managed child starts with its approved plan as input, so a command-backed prompt does not trigger an instruction Ask.

The browser test verifies that the inline approval panel stays open during polling and does not block typing in the conversation. Escape closes it without an approval request or a Goal. Screenshots for the list, proposal, approval panel, filled Option answer, and failed attempt go under `target/formal-reports/manager-browser/` by default. Set `WEBUI_MANAGER_REPORT_DIR` to use another directory.

The Manager browser scenario also pastes a PNG, sends the composer, checks the saved SHA-256 and exact authenticated image bytes, and verifies that the preview is still present after reload (`07-manager-image.png`).

The Quint browser scenario also takes a real approved model into Manager, checks CLI refusals, exact PNG bytes and a non-blocking revision approval, and confirms that only the named child reads the matching model. Set `WEBUI_QUINT_PTY` to a Python 3 executable to capture the same CLI commands in a real PTY alongside the WebUI screenshots.

To exercise the distinct Ask path, run `WEBUI_MANAGER_BROWSER_ASK=1 cargo +1.99.1 test --locked --all-features --lib manager_answer_keeps_live_ask_pending_until_valid_reply` after the same Playwright setup. The Rust fixture starts the production HTTP router on loopback and registers an owned Ask with the real application runtime, without invoking a model. Chromium submits a whitespace-only reply through the form, checks the visible rejection, and then submits a valid reply. Rust verifies delivery to the waiting task. The Ask screenshots are `ask-blank-rejected.png` and `ask-answer.png` in the same report directory. The responsive WebUI GitHub Actions workflow runs both Manager browser scenarios and uploads the screenshots. Without the opt-in variable, the Rust test still runs its ordinary in-process router assertions.

## Managed-child browser boundary

From the repository root, run `bun install --cwd tests/webui --frozen-lockfile --ignore-scripts`, `tests/webui/node_modules/.bin/playwright install chromium` (on Linux use `install --with-deps chromium`), `cargo +1.99.1 build --locked --all-features --bin cruise-runtime`, and `node tests/webui/managed-child.mjs`. The responsive WebUI CI job also runs this test. It starts the production server with disposable HOME/XDG session fixtures and uses authenticated Chromium to check the read-only child label, hidden actions, Run All count, ordinary-session control, and rejection of direct reset, delete, and Tell requests without changing the child state or plan. It does not start a manager or execute Run All. Screenshots go to `target/formal-reports/managed-child-browser/`, or `WEBUI_MANAGED_REPORT_DIR` if set. `WEBUI_BDD_BIN` selects another runtime.

## Planning answer keyboard browser coverage

From the repository root, with Node 26.14.0 and Rust 1.99.1:

```sh
bun install --cwd tests/webui --frozen-lockfile --ignore-scripts
tests/webui/node_modules/.bin/playwright install chromium
cargo +1.99.1 build --locked --all-features --bin cruise-runtime
node tests/webui/ask-keyboard.mjs Meta
node tests/webui/ask-keyboard.mjs Control
cargo +1.99.1 test --locked --all-features --test webui_responsive_bdd
node tests/webui/option-dialog.mjs
```

On Linux, use `playwright install --with-deps chromium` if system dependencies are missing. Each scenario gets a fresh browser context, temporary HOME/XDG directories, disposable Git fixtures and a real daemon bound to an ephemeral port. The shortcut scenarios launch the workflow from the browser, check the SSE question and reload persistence, exercise native validation and newline behavior, check Tell isolation, then intercept the first held answer POST with HTTP 500, check that the competing shortcut does not replay, and forward only the unchanged explicit retry after another competing shortcut. They verify the exact payload, panel removal, and workflow completion with the answer in the visible log. The Send recovery scenario checks that both controls re-enable and preserve the draft and request ID after HTTP 500, then verifies the original payload and panel removal after a successful retry. No external provider or credentials are used.

GitHub Actions runs both modifiers through the Chromium Gherkin target in `scripts/check_responsive_webui_bdd.sh`. The existing artifact upload includes `target/formal-reports/ask-keyboard-browser/{meta,control}/{empty-answer,in-flight,completed}.png`. Native validation and disabled controls are asserted by the test rather than inferred from the screenshots.

## Exec browser contract

From the repository root, run `bun install --cwd tests/webui --frozen-lockfile --ignore-scripts`, `tests/webui/node_modules/.bin/playwright install chromium` (on Linux use `install --with-deps chromium`), `cargo +1.99.1 build --locked --all-features --bin cruise-runtime`, then `node tests/webui/exec-browser.mjs`. The test launches the production daemon and Chromium with isolated temporary HOME, XDG directories, workflows and local Git repository. It checks explicit Exec, rejected issue-only input and its error toast, force_exec action selection and execution, real marker files in the working directory, and absence of additional Git worktrees. It uses no external services or credentials. Screenshots are saved in `target/formal-reports/exec-browser/`, configurable with `WEBUI_EXEC_REPORT_DIR`; `WEBUI_BDD_BIN` overrides the runtime path.

## Language browser regression

From the repository root, run `bun install --cwd tests/webui --frozen-lockfile --ignore-scripts`, `tests/webui/node_modules/.bin/playwright install chromium` (on Linux use `install --with-deps chromium`), `cargo +1.99.1 build --locked --all-features --bin cruise-runtime`, then `node tests/webui/language.mjs`. The test creates and removes isolated HOME/XDG session data, starts the production runtime on an ephemeral port, and exercises desktop and mobile language selection, persistence, invalid-cookie fallback, and a graph loading failure. Screenshots are saved under `target/formal-reports/language-browser/`, overridable with `WEBUI_LANGUAGE_REPORT_DIR`. The responsive WebUI CI workflow runs the contract and uploads its reports. The graph failure deliberately blocks the external Mermaid CDN, not the application server.

Run `node tests/webui/sse-language.mjs` after the same setup to exercise real run-all events with independent English and Japanese browser connections, asserting localized SSE partials, DOM updates, and notifications. It initializes a disposable Git repository and removes it afterwards. Its screenshots use the same report directory.

## Verify browser tests

The secret-free boundary suite runs `node tests/webui/verify-boundary.mjs` after the runtime is built and Chromium is installed. It uses real production rendering with isolated HOME/XDG and persisted sessions. It checks that Verify is offered for an approval session with a plan, and hidden for a missing plan, Draft, and Planned, plus the mobile approval view. With a restricted system-only executable PATH and no credentials it clicks Verify, asserts the production POST and the missing jcode executable error in the UI, and checks the saved plan is preserved. Screenshots, including the error, go under `target/formal-reports/verify-boundary-browser/` (override with `WEBUI_VERIFY_BOUNDARY_REPORT_DIR`). Responsive WebUI CI runs it and uploads the screenshots. No provider is mocked or executed and no specification is verified by this boundary test.

The separate paid real-provider test can be run locally:

From the repository root, install the pinned Node and Rust versions and browser prerequisites above, and provide an Anthropic provider API key, then run:

```sh
bun install --cwd tests/webui --frozen-lockfile --ignore-scripts
bun install --cwd tests/formal --frozen-lockfile --ignore-scripts
tests/webui/node_modules/.bin/playwright install chromium
cargo +1.99.1 build --locked --all-features --bin cruise-runtime
ANTHROPIC_API_KEY=... node tests/webui/verify-real.mjs
```

This invokes an Anthropic model through jcode and can incur charges. It creates isolated HOME/XDG and session data, runs the production runtime, and uses real Quint from `tests/formal`; Alloy and Java must also be installed and configured if Alloy checking is desired. It asserts a Draft boundary, the Verify POST, a real formal report and checker stage, and preservation of the saved plan. Screenshots go to `target/formal-reports/verify-browser/` or `WEBUI_VERIFY_REPORT_DIR`. `WEBUI_BDD_BIN` selects a runtime and `WEBUI_VERIFY_MODEL` selects a jcode model reference. The stochastic provider may generate invalid specs or fail, and the test does not claim a passing formal verdict or complete correctness of the generated model. Screenshots may contain provider output and should be handled accordingly.

The paid test is not run in CI. The separate pre-existing `verify.mjs` uses a deterministic command fixture and is not evidence of real-provider success.

## Tell browser regression

From the repository root, install the pinned dependencies and browser, build the production runtime, and run the Tell contract:

```sh
bun install --cwd tests/webui --frozen-lockfile --ignore-scripts
tests/webui/node_modules/.bin/playwright install chromium
cargo +1.99.1 build --locked --all-features --bin cruise-runtime
node tests/webui/tell-dialog.mjs
node tests/webui/tell-negative.mjs
```

On Linux, Chromium's system libraries must also be installed (the existing CI setup uses `playwright install --with-deps chromium`). The test uses an isolated temporary HOME, XDG data directory and Git repository. It exercises the actual WebUI and a real running workflow, without an external agent or credentials. Screenshots of the planned boundary, rejected blank instruction, editor, accepted submission and Info audit are saved under `target/formal-reports/tell-browser/`. The negative control removes the Tell button from a temporary asset copy and requires the same browser contract to fail on that missing button. The WebUI CI workflow runs both and uploads `target/formal-reports/`.

## Per-event notifications browser regression

Run `cargo +1.99.1 build --locked --all-features --bin cruise-runtime` and `node tests/webui/notifications.mjs` from the repository root after installing the pinned Playwright dependencies and Chromium. The existing responsive WebUI CI job runs this test and uploads screenshots under `target/formal-reports/notification-browser/`. `WEBUI_BDD_BIN` selects a different runtime. Seven real workflows run through the browser in an isolated temporary Git repository, including option dialogs and deterministic no-file-changes failures. A browser EventSource observes production SSE and a local HTTP server receives real webhook POSTs. The test checks completed, action-required, and failed event opt-out and opt-in, plus a disabled master with completed-event opt-in, alongside the corresponding visible toasts. The option scenarios also answer the real dialog and complete their workflows. Negative SSE assertions observe a bounded 500 ms window after the toast. This does not exercise OS desktop notification display, sound, or plan-ready events.

## Workflow category browser regression

From the repository root, install the locked dependencies and browser, build the production runtime, and run the isolated browser test:

```sh
bun install --cwd tests/webui --frozen-lockfile --ignore-scripts
tests/webui/node_modules/.bin/playwright install chromium
cargo +1.99.1 build --locked --all-features --bin cruise-runtime
node tests/webui/workflow-categories.mjs
```

On Linux, use `playwright install --with-deps chromium` if system libraries are missing. Screenshots are written to `target/formal-reports/workflow-categories/` and uploaded by the existing responsive WebUI CI job. The test creates and removes its own HOME, XDG directories, workflow files, and session fixtures. It uses the production server, templates, and HTMX endpoints, without external credentials.

## Workflow flag button browser regression

From the repository root, run `bun install --cwd tests/webui --frozen-lockfile --ignore-scripts`, `tests/webui/node_modules/.bin/playwright install chromium` (use `install --with-deps chromium` on Linux if needed), `cargo +1.99.1 build --locked --all-features --bin cruise-runtime`, then `node tests/webui/flag-buttons.mjs`. The responsive WebUI CI job runs this contract with the same runtime build and pinned browser as the other WebUI tests.

The test uses the production WebUI and local, provider-free workflows in isolated HOME/XDG directories. It checks keyboard and mouse activation, focus, preview request coordination, responsive layout, and persisted flags and step skips in both editors. The race checks delay delivery of real preview responses without replacing their contents. `WEBUI_BDD_BIN` selects an alternate runtime.

Screenshots of both narrow themes, the pending preview, the no-flags workflow, and reopened Settings are saved to `target/formal-reports/flag-buttons-browser/` (override with `WEBUI_FLAG_BUTTONS_REPORT_DIR`) and uploaded by the existing CI report step.

## Local merge browser contract

After installing the pinned dependencies and Chromium as described below, build the runtime with `cargo +1.99.1 build --locked --all-features --bin cruise-runtime`, then run `node tests/webui/local-merge.mjs` from the repository root. Set `WEBUI_BDD_BIN` to use a different prebuilt runtime. This runs the production server and real Chromium against disposable Git repositories and isolated HOME/XDG directories. It covers confirmation cancellation, staging committed and uncommitted work, dirty-base rejection, and squash merge with cleanup, checking browser feedback and Git/session state. It never modifies the checkout running the test.

The test saves stage success, dirty-base error, and merge success screenshots under `target/formal-reports/local-merge-browser/` (override with `WEBUI_LOCAL_MERGE_REPORT_DIR`). The existing WebUI CI workflow runs this contract and uploads the report directory.

## Auto-requeue browser coverage

With Node 26.14.0 and Rust 1.99.1, from the repository root run:

```sh
bun install --cwd tests/webui --frozen-lockfile --ignore-scripts
tests/webui/node_modules/.bin/playwright install chromium
cargo +1.99.1 build --locked --all-features --bin cruise-runtime
node tests/webui/auto-requeue.mjs all
node tests/webui/auto-requeue.mjs header
```

On Linux install Chromium's system dependencies as described below. The test isolates its HOME and session data and saves screenshots to `target/formal-reports/auto-requeue-browser/`. It checks settings persistence and validation, counter display and a Run All retry. The retry uses a scripted command provider, so it does not verify a real external provider. The existing responsive WebUI CI workflow runs both scenarios and uploads the reports.

## PR retry browser boundaries

With Node 26.14.0, Rust 1.99.1, Git and the GitHub CLI installed, run from the repository root:

```sh
bun install --cwd tests/webui --frozen-lockfile --ignore-scripts
tests/webui/node_modules/.bin/playwright install chromium
cargo +1.99.1 build --locked --all-features --bin cruise-runtime
node tests/webui/pr-failed-real.mjs
```

On Linux, use `playwright install --with-deps chromium` for system dependencies. The script runs the production server and real Git against disposable local repositories and writes screenshots to `target/formal-reports/pr-failed-browser/` (override with `WEBUI_PR_REPORT_DIR`). It checks the no-commits completion boundary and a real push failure, including persisted phase and no workflow rerun. It does not create an actual forge PR or verify successful publication or existing-PR reuse, which require an appropriate real forge and credentials. CI runs these secret-free boundaries and uploads the screenshots with the other WebUI reports.

## PR form browser regression

Build the production runtime with `cargo +1.99.1 build --locked --all-features --bin cruise-runtime`, install the pinned Playwright browser, then run `bun run --cwd tests/webui test:pr-form`. `WEBUI_BDD_BIN` selects a runtime and `WEBUI_PR_REPORT_DIR` overrides the screenshot directory (default `target/formal-reports/pr-form-browser`). The test starts the real server with an isolated temporary HOME/XDG tree, exercises source switching, browser number validation, and real draft endpoint rejection of zero and u64 overflow. It saves screenshots and cleans up its temporary data. It does not contact a forge or use fake services. A real successful PR-backed session needs a reachable GitHub repository and authentication, so this secret-free test does not claim that coverage.

## Diff browser regression

From the repository root, install the pinned Playwright package and Chromium, build the production runtime, and run the dedicated test:

```sh
bun install --cwd tests/webui --frozen-lockfile --ignore-scripts
tests/webui/node_modules/.bin/playwright install chromium
cargo +1.99.1 build --locked --all-features --bin cruise-runtime
node tests/webui/diff-browser.mjs
```

On Linux, install Chromium system dependencies as well with `tests/webui/node_modules/.bin/playwright install --with-deps chromium`. The responsive WebUI workflow runs the test and uploads `target/formal-reports/diff-browser/`, containing changed, refresh, empty, unavailable and error screenshots. The test uses a real runtime, real HTMX requests and an isolated temporary Git repository and worktree, not the project repository. It verifies a changed file, refresh after an external edit, an empty diff, an unavailable session branch and an error for a nonexistent Git branch. `WEBUI_BDD_BIN` selects an alternative runtime and `WEBUI_DIFF_REPORT_DIR` overrides the screenshot directory.

## Graph flag browser regression

After installing the pinned browser dependencies, run `cargo +1.99.1 build --locked --all-features --bin cruise-runtime` followed by `node tests/webui/graph-flags.mjs` from the repository root. The existing WebUI CI job runs this test and uploads `target/formal-reports/graph-browser/`. `WEBUI_BDD_BIN` can select another runtime and `WEBUI_GRAPH_REPORT_DIR` changes the screenshot directory. The test uses a temporary HOME/XDG tree and changes persisted flags externally, exercising real Graph tab HTMX requests for off, on, off again, and an all-disabled graph. It asserts the server's Mermaid source and projected edges, not that the externally loaded Mermaid CDN successfully rendered SVG. Screenshots capture the browser state at the swap and may show Mermaid source if the CDN has not loaded.

Run from the repository root:

```sh
bash scripts/check_responsive_webui_bdd.sh
```

Prerequisites: Rust **1.99.1** and build dependencies, Node.js **26.14.0**, Bun **1.5.0**, and Playwright's Chromium system libraries. The script runs `bun install --cwd tests/webui --frozen-lockfile --ignore-scripts`, installs the locked browser revision (including Linux system dependencies with `playwright install --with-deps chromium`), then executes `cargo +1.99.1 test --locked --all-features --test webui_responsive_bdd` and `node tests/webui/negative-controls.mjs`. Browser prerequisites are mandatory: missing Node, missing Chromium, crashes, undefined steps, pending/skipped steps, unknown bridge contracts and assertion failures all fail the suite. This explicit integration target is not silently included in ordinary `cargo test` on machines without browsers. The provider-native CI job always runs it explicitly.

The runner follows the existing `tests/*_bdd.rs` Rust Cucumber **0.23.0** convention. Rust invokes a bounded Node Playwright bridge once per scenario. Node owns the production `cruise-runtime daemon serve --port 0 --webui-dir <repo>/webui` child, parses its `cruise daemon WebUI login: ...` startup line, and navigates to that login URL first so Chromium receives the `cruise_webui` cookie before visiting pages or making WebUI requests. It gives the daemon an isolated HOME/XDG tree with persisted session/plan/log fixture inputs, then closes Chromium and the server after assertions. Cargo builds the real binary. In the Planning shortcut scenarios, Playwright holds the first answer POST and returns HTTP 500 without forwarding it. The test checks that a competing shortcut does not replay before an explicit retry, then holds that retry through another competing shortcut before forwarding it unchanged to the real daemon. In the Send recovery scenario, Playwright returns HTTP 500 without forwarding the first attempt, then forwards the retry unchanged to the real daemon. Nothing replaces HTMX, inserts synthetic template markup, or substitutes a fake DOM. The generated CSS endpoint, production TSX renderer and production JavaScript execute together. Local Playwright dependency pins and lockfile are independent of `tests/formal`. Raw HTTP clients include the same authentication cookie.

The merge preview uses a strict temporary `gh` executable at the external forge boundary, returning 50 checks to the **real** production PR inspection/parser/HTTP handler/template. It rejects mutation commands and never contacts GitHub. Publish is previewed and canceled, never submitted. The option scenario executes a real map-shaped workflow through the production run endpoint, receives the actual SSE option dialog, submits text to the real option-answer handler and checks the successor shell step's file effect. The option and Run All scenarios create and remove unrelated temporary Git repositories with fixture commits, never commit in this repository or any linked worktree. Run All scrolling uses 21 isolated persisted sessions executing harmless shell commands, each emitting 40 real log lines. All 21 workflows must complete, their real log must overflow and follow actual SSE updates, and their results must remain reachable. No result or log markup is mocked.

`WEBUI_BDD_BIN` selects a prebuilt runtime for direct bridge debugging, for example `node tests/webui/browser.mjs layout 360 640`. `WEBUI_BDD_ASSETS` selects an asset directory for negative controls. Normal Cargo execution always selects its own freshly built runtime. The bridge has a 90-second watchdog and a 20-second server startup deadline.

## Requirement mapping

- R1: toggle via pointer and keyboard, backdrop hit testing, Escape focus restoration, closed-drawer Tab exclusion, real session/New/Run All navigation, cancelled native confirmation with zero POSTs, actual sidebar poll, settings overlay.
- R2: keyboard + pointer desktop resizing, localStorage and reload persistence, invalid stored width defaulting, min/max clamping, mobile width overriding saved width, exact 767/768 boundary reset in both directions. The desktop column remains visible.
- R3/R4: viewport-height app, real New Session controls, long session title/input/path, document/main bounds at 360, 375 and 767 pixels.
- R5: overflowing session header scrolls main while tabs remain reachable, real Plan/Log swaps, saved log internal scrolling with 70dvh cap. A separate live Run All scenario keeps all 21 results reachable in main on mobile and checks desktop internal scrolling.
- R6: all four production dialog variants. Settings and Publish previews fit the viewport. A 50-check Merge preview and an 18-choice live Option dialog overflow internally while keeping buttons/text entry reachable, including at 320px viewport height.
- R7: server-produced error toast after invalid settings submission fits viewport.
- R8: computed New Session, session-settings, editor, Settings modal and live Option text-control sizes are at least 16px on mobile. This checks the CSS prerequisite, not physical iOS auto-zoom behavior.
- R9: persisted Markdown containing long words, a wide table and code reaches the real Markdown renderer. Document does not overflow and the table actually scrolls horizontally.

The browser package is pinned to Playwright **1.62.1** and its lockfile records integrity hashes. That release selects Chromium **151.0.7922.34**, revision **1234**. The wrapper logs the actual launched browser version. The Rust bridge removes Cargo-only dynamic-library search variables before starting Node because leaking them into Chromium helpers causes renderer crashes on macOS.

Negative controls first select `undefined-control.feature` through the test-only `WEBUI_BDD_FEATURE` override and require the real Rust runner to fail its undefined/skipped step. That deliberately invalid fixture is outside the normal feature path. They then copy production assets to a temporary directory and run the same browser contracts against the real server. Removing Escape focus restoration must fail its focus assertion. Forcing mobile text controls to 14px must fail the computed-font assertion. A crash or unrelated failure does not count as detecting a mutant.

The browser uses reduced motion for deterministic observation, not arbitrary transition sleeps. The drawer scenario explicitly asserts that reduced-motion styling wins even while open and that the mobile header responds to dark mode. Assertions use computed layout, hit testing, native dialogs, network requests, localStorage, keyboard focus and real HTMX swaps rather than checking CSS source strings. The suite does not claim physical iOS behavior or exhaustive browser coverage.
# Failed exec inventory boundary

From the repository root, using the browser workflow's pinned Node 26.14.0 and Rust 1.99.1:

```sh
bun install --cwd tests/webui --frozen-lockfile
tests/webui/node_modules/.bin/playwright install chromium # macOS; add --with-deps on Linux CI
cargo +1.99.1 build --locked --all-features --bin cruise-runtime
node tests/webui/exec-recovery-inventory.mjs
```

The test starts the production daemon on a dynamic loopback port with a disposable HOME and XDG tree, then logs in through the real WebUI. It seeds ordinary and exec failed records in the durable format, checks sidebar exclusion on initial render and after HTMX polling updates the ordinary row, opens the ordinary failure detail, and checks that Run All is disabled. It deletes its temporary state on normal completion and handled failures. If the 90-second watchdog expires, the disposable HOME and XDG state may remain. No workflow commands, CLI recovery actions, or external services are exercised. Screenshots are written to `target/formal-reports/exec-recovery-browser/` and uploaded by the Responsive WebUI CI workflow.
